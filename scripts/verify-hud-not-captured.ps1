# Invariant 4 on Windows: the HUD never appears in the capture.
#
#     ./scripts/verify-hud-not-captured.ps1 <lookit.exe> <folder for the pictures>
#
# Takes the same region three times: without the app, with the HUD made
# capturable on purpose, and normally. The second must differ from the first, or
# the HUD was not there to hide. The third must equal the first, or it shows,
# even as a black box. Nothing else may move on the desktop meanwhile.
#
# The app gets its own config folder and a port nothing listens on, so it
# reaches neither your OBS nor your config.
param([Parameter(Mandatory)] [string] $Exe, [Parameter(Mandatory)] [string] $Out)
$ErrorActionPreference = 'Stop'
$Exe = (Resolve-Path $Exe).Path
$Out = (New-Item -ItemType Directory -Force $Out).FullName

Add-Type -AssemblyName System.Drawing
Add-Type @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public static class Win {
    public struct Rect { public int L, T, R, B; }
    public delegate bool Each(IntPtr w, IntPtr l);
    [DllImport("user32.dll")] static extern bool EnumWindows(Each f, IntPtr l);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr w, out uint p);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr w);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr w, out Rect r);
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    public static List<Rect> Shown(uint pid) {
        var found = new List<Rect>();
        EnumWindows((w, l) => {
            uint p; Rect r;
            GetWindowThreadProcessId(w, out p);
            if (p == pid && IsWindowVisible(w) && GetWindowRect(w, out r) && r.R > r.L + 20 && r.B > r.T + 20) found.Add(r);
            return true;
        }, IntPtr.Zero);
        return found;
    }
}
'@
[void][Win]::SetProcessDpiAwarenessContext([IntPtr](-4))
[void][Win]::SetCursorPos(5, 5)

$appdata = Join-Path ([IO.Path]::GetTempPath()) "lookit-verify-$PID"
[void](New-Item -ItemType Directory -Force "$appdata\lookit")
'{"obs":{"host":"127.0.0.1","port":45599,"password":""}}' | Set-Content "$appdata\lookit\config.json"

function Shoot([string] $name) {
    $size = [Drawing.Size]::new(1024, 768)
    $picture = [Drawing.Bitmap]::new($size.Width, $size.Height)
    [Drawing.Graphics]::FromImage($picture).CopyFromScreen(0, 0, 0, 0, $size)
    $picture.Save("$Out\$name.png")
    $picture
}

function Shoot-With([string] $capturable, [string] $name) {
    $env:APPDATA = $appdata
    $env:LOOKIT_HUD_CAPTURABLE = $capturable
    $app = Start-Process $Exe -PassThru -RedirectStandardError "$Out\$name.log"
    try {
        for ($i = 0; $i -lt 60 -and [Win]::Shown($app.Id).Count -eq 0; $i++) { Start-Sleep -Milliseconds 500 }
        Start-Sleep 3
        if ($app.HasExited) { throw "the app exited with $($app.ExitCode)" }
        $shown = [Win]::Shown($app.Id)
        if ($shown.Count -eq 0) { throw "no HUD on screen ($name)" }
        foreach ($r in $shown) { Write-Host "  HUD at $($r.L),$($r.T) to $($r.R),$($r.B) ($name)" }
        $picture = Shoot $name
        $picture, $shown[0]
    } finally {
        Stop-Process -Id $app.Id -Force -ErrorAction SilentlyContinue
        $app.WaitForExit()
        Get-Content "$Out\$name.log"
    }
}

function Differing($a, $b, $r) {
    $count = 0
    for ($y = [Math]::Max(0, $r.T); $y -lt [Math]::Min($a.Height, $r.B); $y++) {
        for ($x = [Math]::Max(0, $r.L); $x -lt [Math]::Min($a.Width, $r.R); $x++) {
            if ($a.GetPixel($x, $y) -ne $b.GetPixel($x, $y)) { $count++ }
        }
    }
    $count
}

$env0 = $env:APPDATA
try {
    $without = Shoot 'without'
    $capturable, $at = Shoot-With '1' 'capturable'
    $excluded, $hidden = Shoot-With '0' 'excluded'
    $seen = Differing $without $capturable $at
    $leaked = Differing $without $excluded $hidden
    Write-Host "pixels that differ from the empty desktop: $seen capturable, $leaked excluded"
    if ($seen -lt 500) { throw 'the capturable HUD was not in the picture, so this proves nothing' }
    if ($leaked -ne 0) { throw 'the HUD shows in the capture' }
    Write-Host 'PASS'
} finally {
    $env:APPDATA = $env0
    Remove-Item -Recurse -Force $appdata
}
