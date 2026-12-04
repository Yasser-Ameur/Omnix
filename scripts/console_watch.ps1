<#
.SYNOPSIS
Counts console windows while something runs, to catch a child process that
flashes one (docs/omnix-desktop.md, "No console windows").

.DESCRIPTION
Every 50 ms for -Seconds seconds it lists the top level windows
(EnumWindows) and counts the visible ones of class ConsoleWindowClass, a
classic conhost window. On Windows 11 with Windows Terminal as the default
terminal, a console created without a parent console is handed to Terminal
instead and shows as a CASCADIA_HOSTING_WINDOW_CLASS window, with a
PseudoConsoleWindow owned by the console process itself, so both classes
are counted too. Windows present at the start are the baseline. It prints
the peak count of ConsoleWindowClass windows alone, the peak of all three
classes and its rise above the baseline, and every new window seen with the
time, its class, title, and the process that owns the window with its
parent and command line.

What it can attribute: a ConsoleWindowClass or PseudoConsoleWindow window
belongs to the console program itself, so its process and parent name the
spawner (left blank when that process has already exited). A Terminal
window always belongs to WindowsTerminal.exe, so it never names the
program that asked for it; its title (often the program's path) and a
PseudoConsoleWindow seen at the same moment are the only leads.

.EXAMPLE
pwsh -File scripts/console_watch.ps1 -Seconds 30
#>
param(
    [int]$Seconds = 20,
    [int]$IntervalMs = 50
)

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class ConsoleWatch {
    delegate bool EnumProc(IntPtr hwnd, IntPtr lparam);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc cb, IntPtr lparam);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr hwnd, StringBuilder buf, int max);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr hwnd, StringBuilder buf, int max);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);

    public class Win {
        public long Hwnd; public string Class; public string Title; public bool Visible; public uint Pid;
    }

    static readonly string[] Watched = { "ConsoleWindowClass", "CASCADIA_HOSTING_WINDOW_CLASS", "PseudoConsoleWindow" };

    public static List<Win> Snapshot() {
        var found = new List<Win>();
        EnumWindows((hwnd, lp) => {
            var cls = new StringBuilder(256);
            GetClassNameW(hwnd, cls, cls.Capacity);
            var name = cls.ToString();
            if (Array.IndexOf(Watched, name) < 0) return true;
            var title = new StringBuilder(512);
            GetWindowTextW(hwnd, title, title.Capacity);
            uint pid;
            GetWindowThreadProcessId(hwnd, out pid);
            found.Add(new Win { Hwnd = hwnd.ToInt64(), Class = name, Title = title.ToString(), Visible = IsWindowVisible(hwnd), Pid = pid });
            return true;
        }, IntPtr.Zero);
        return found;
    }
}
'@

function Count-Classic($wins) {
    @($wins | Where-Object { $_.Class -eq 'ConsoleWindowClass' -and $_.Visible }).Count
}
function Count-Visible($wins) {
    @($wins | Where-Object { $_.Visible }).Count
}

$start = [ConsoleWatch]::Snapshot()
$baselineHwnds = @{}
foreach ($w in $start) { $baselineHwnds[$w.Hwnd] = $true }
$baseline = Count-Visible $start
$peak = $baseline
$classicBaseline = Count-Classic $start
$classicPeak = $classicBaseline
$new = [ordered]@{}
$deadline = (Get-Date).AddSeconds($Seconds)
$samples = 0

while ((Get-Date) -lt $deadline) {
    $now = [ConsoleWatch]::Snapshot()
    $samples++
    $count = Count-Visible $now
    if ($count -gt $peak) { $peak = $count }
    $classic = Count-Classic $now
    if ($classic -gt $classicPeak) { $classicPeak = $classic }
    foreach ($w in $now) {
        if ($baselineHwnds.ContainsKey($w.Hwnd) -or $new.Contains($w.Hwnd)) { continue }
        $cim = Get-CimInstance Win32_Process -Filter "ProcessId=$($w.Pid)" -ErrorAction SilentlyContinue
        $parent = if ($cim) { Get-CimInstance Win32_Process -Filter "ProcessId=$($cim.ParentProcessId)" -ErrorAction SilentlyContinue }
        $line = "$($cim.CommandLine)" -replace '\s+', ' '
        if ($line.Length -gt 120) { $line = $line.Substring(0, 120) + '...' }
        $new[$w.Hwnd] = [pscustomobject]@{
            At      = (Get-Date).ToString("HH:mm:ss.ff")
            Class   = $w.Class
            Visible = $w.Visible
            Title   = $w.Title
            Process = "$($cim.Name) ($($w.Pid)) from $($parent.Name) ($($cim.ParentProcessId)): $line"
        }
    }
    Start-Sleep -Milliseconds $IntervalMs
}

"samples: $samples over $Seconds s"
"peak visible ConsoleWindowClass: $classicPeak (baseline $classicBaseline)"
"peak visible console windows, all three classes: $peak (baseline $baseline, above baseline: $($peak - $baseline))"
"new windows seen: $($new.Count) (visible: $(@($new.Values | Where-Object Visible).Count))"
foreach ($entry in $new.Values) {
    "  $($entry.At) [$($entry.Class)] visible=$($entry.Visible) title='$($entry.Title)' process=$($entry.Process)"
}
