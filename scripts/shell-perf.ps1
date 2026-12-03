# Idle cost of wiri-shell: process CPU and cycles over one quiet interval, plus memory,
# threads and handles. Modeled on docs/PERF.md: one single sleep with no sampling, input or
# IPC from this script in between; CPU is kernel+user TotalProcessorTime, whose counter moves in
# 15.625 ms steps, so "0 ms" means "below one counter increment".
#
# Usage (from the repo root, or anywhere: paths are anchored to the script):
#   .\scripts\shell-perf.ps1                                  # shell\target\release\wiri-shell.exe
#   .\scripts\shell-perf.ps1 -Exe C:\tmp\wiri-shell.exe -Json
#   .\scripts\shell-perf.ps1 -WarmupSeconds 5 -MeasureSeconds 30 -ShellArgs '--pipe','\\.\pipe\x'
#
# The shell is started with `--exit-after N` (warm-up + measurement + a margin) so it always
# quits by itself and removes its app bar; this script never kills it unless that fails. It never
# passes `--hide-taskbar` and refuses to forward it. It sends nothing to a running wiri daemon; it
# only reports whether one is running, since the bars connect to it if it is.

param(
    [string]$Exe,
    [double]$WarmupSeconds = 5,
    [double]$MeasureSeconds = 30,
    [string[]]$ShellArgs = @(),
    [switch]$Json
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
if (-not $Exe) { $Exe = Join-Path $repoRoot 'shell\target\release\wiri-shell.exe' }
$Exe = (Resolve-Path $Exe).Path
if ($ShellArgs | Where-Object { $_ -like '--hide-taskbar*' -or $_ -like '--restore-taskbar*' -or $_ -like '--exit-after*' }) {
    throw 'shell-perf.ps1 does not forward --hide-taskbar, --restore-taskbar or --exit-after.'
}

if (-not ('ShellPerf.Native' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
namespace ShellPerf {
public static class Native {
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool QueryProcessCycleTime(IntPtr process, out ulong cycles);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool QueryThreadCycleTime(IntPtr thread, out ulong cycles);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr OpenThread(uint access, bool inherit, uint tid);
    [DllImport("kernel32.dll")]
    static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll")]
    static extern int GetThreadDescription(IntPtr thread, out IntPtr description);
    [DllImport("kernel32.dll")]
    static extern IntPtr LocalFree(IntPtr mem);
    [DllImport("user32.dll")]
    static extern uint GetGuiResources(IntPtr process, uint flags);
    [StructLayout(LayoutKind.Sequential)]
    struct LASTINPUTINFO { public uint cbSize; public uint dwTime; }
    [DllImport("user32.dll")]
    static extern bool GetLastInputInfo(ref LASTINPUTINFO info);
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")]
    static extern bool SystemParametersInfoW(uint action, uint param, ref RECT rect, uint winIni);

    const uint THREAD_QUERY_LIMITED_INFORMATION = 0x0800;

    public static long ProcessCycles(IntPtr process) {
        ulong c; return QueryProcessCycleTime(process, out c) ? (long)c : -1;
    }
    public static uint Gdi(IntPtr process) { return GetGuiResources(process, 0); }
    public static uint User(IntPtr process) { return GetGuiResources(process, 1); }
    public static uint LastInputTick() {
        var i = new LASTINPUTINFO(); i.cbSize = (uint)Marshal.SizeOf(i);
        return GetLastInputInfo(ref i) ? i.dwTime : 0;
    }
    public static string PrimaryWorkArea() {
        var r = new RECT();
        if (!SystemParametersInfoW(0x0030 /* SPI_GETWORKAREA */, 0, ref r, 0)) return "?";
        return r.Left + "," + r.Top + "," + r.Right + "," + r.Bottom;
    }
    // Per-thread cycles and descriptions (gpui names its threads, e.g. "VSyncProvider").
    public static Dictionary<uint, Tuple<string, long>> Threads(int[] tids) {
        var d = new Dictionary<uint, Tuple<string, long>>();
        foreach (var t in tids) {
            IntPtr h = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, (uint)t);
            if (h == IntPtr.Zero) continue;
            ulong c; long cycles = QueryThreadCycleTime(h, out c) ? (long)c : -1;
            string name = "";
            IntPtr p;
            if (GetThreadDescription(h, out p) >= 0 && p != IntPtr.Zero) {
                name = Marshal.PtrToStringUni(p); LocalFree(p);
            }
            CloseHandle(h);
            d[(uint)t] = Tuple.Create(name, cycles);
        }
        return d;
    }
}
}
'@
}

function Get-ThreadIds([System.Diagnostics.Process]$p) {
    $p.Refresh()
    return [int[]]@($p.Threads | ForEach-Object { $_.Id })
}

$daemon = @(Get-Process -Name wiri -ErrorAction SilentlyContinue)
$exitAfter = [math]::Ceiling($WarmupSeconds + $MeasureSeconds + 3)
$argList = @('--exit-after', "$exitAfter") + $ShellArgs
$workAreaBefore = [ShellPerf.Native]::PrimaryWorkArea()

$psi = New-Object System.Diagnostics.ProcessStartInfo $Exe
# Quoted by hand: ProcessStartInfo.ArgumentList is missing in Windows PowerShell 5.1.
$psi.Arguments = ($argList | ForEach-Object { '"' + ($_ -replace '"', '\"') + '"' }) -join ' '
$psi.UseShellExecute = $false
$psi.WorkingDirectory = Split-Path -Parent $Exe
$proc = [System.Diagnostics.Process]::Start($psi)
$handle = $proc.Handle   # keep a handle so counters stay readable until we are done

try {
    Start-Sleep -Milliseconds ([int]($WarmupSeconds * 1000))
    if ($proc.HasExited) { throw "wiri-shell exited during warm-up (code $($proc.ExitCode))" }

    # --- interval start ---
    $proc.Refresh()
    $threads0 = [ShellPerf.Native]::Threads((Get-ThreadIds $proc))
    $input0 = [ShellPerf.Native]::LastInputTick()
    $cpu0 = $proc.TotalProcessorTime
    $cyc0 = [ShellPerf.Native]::ProcessCycles($handle)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    Start-Sleep -Milliseconds ([int]($MeasureSeconds * 1000))
    $elapsed = $sw.Elapsed.TotalSeconds
    $proc.Refresh()
    $cpu1 = $proc.TotalProcessorTime
    $cyc1 = [ShellPerf.Native]::ProcessCycles($handle)
    $input1 = [ShellPerf.Native]::LastInputTick()
    # --- interval end ---
    if ($proc.HasExited) { throw 'wiri-shell exited during the measurement' }

    $threads1 = [ShellPerf.Native]::Threads((Get-ThreadIds $proc))
    $perThread = foreach ($tid in $threads1.Keys) {
        $before = if ($threads0.ContainsKey($tid)) { $threads0[$tid].Item2 } else { 0 }
        [pscustomobject]@{
            tid    = $tid
            name   = $threads1[$tid].Item1
            cycles = $threads1[$tid].Item2 - $before
        }
    }
    $perThread = @($perThread | Where-Object { $_.cycles -gt 0 } | Sort-Object cycles -Descending)

    $cpuMs = ($cpu1 - $cpu0).TotalMilliseconds
    $result = [ordered]@{
        exe                   = $Exe
        exe_sha256            = (Get-FileHash -Algorithm SHA256 $Exe).Hash
        daemon_running        = $daemon.Count -gt 0
        interval_s            = [math]::Round($elapsed, 3)
        cpu_ms                = [math]::Round($cpuMs, 3)
        one_core_percent      = [math]::Round($cpuMs / ($elapsed * 10), 4)
        cycles                = $cyc1 - $cyc0
        user_input_during     = $input0 -ne $input1
        private_bytes         = $proc.PrivateMemorySize64
        working_set_bytes     = $proc.WorkingSet64
        threads               = $proc.Threads.Count
        handles               = $proc.HandleCount
        gdi_objects           = [ShellPerf.Native]::Gdi($handle)
        user_objects          = [ShellPerf.Native]::User($handle)
        thread_cycles         = $perThread
        exit_code             = $null
        work_area_before      = $workAreaBefore
        work_area_after       = $null
    }
}
finally {
    if (-not $proc.WaitForExit(($exitAfter + 20) * 1000)) {
        Write-Warning 'wiri-shell did not exit after --exit-after; killing it (its app bar may linger until Explorer notices)'
        $proc.Kill()
        $proc.WaitForExit()
    }
}
Start-Sleep -Milliseconds 500   # let Explorer apply the app bar removal
$result.exit_code = $proc.ExitCode
$result.work_area_after = [ShellPerf.Native]::PrimaryWorkArea()

if ($Json) {
    $result | ConvertTo-Json -Depth 4
    return
}

$mb = { param($b) '{0:N1} MB' -f ($b / 1MB) }
$cpuNote = if ($result.cpu_ms -eq 0) { ' (below the 15.625 ms counter step)' } else { '' }
[pscustomobject][ordered]@{
    'Executable'              = $result.exe
    'Daemon running'          = $result.daemon_running
    'Interval'                = '{0:N3} s' -f $result.interval_s
    'CPU, kernel+user'        = ('{0:N1} ms' -f $result.cpu_ms) + $cpuNote
    'One-core %'              = '{0:N3} %' -f $result.one_core_percent
    'Cycles'                  = '{0:N0}' -f $result.cycles
    'User input during'       = $result.user_input_during
    'Private bytes'           = & $mb $result.private_bytes
    'Working set'             = & $mb $result.working_set_bytes
    'Threads'                 = $result.threads
    'Handles'                 = $result.handles
    'GDI / USER objects'      = "$($result.gdi_objects) / $($result.user_objects)"
    'Exit code'               = $result.exit_code
    'Primary work area after' = $result.work_area_after
} | Format-List
'Threads that ran during the interval (cycles):'
$result.thread_cycles | Format-Table @{ n = 'TID'; e = { $_.tid } }, @{ n = 'Name'; e = { $_.name } },
                 @{ n = 'Cycles'; e = { '{0:N0}' -f $_.cycles }; a = 'Right' } -AutoSize
