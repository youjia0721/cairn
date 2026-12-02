param(
    [string]$Name = "shot",
    [string]$Pane = "",
    [string]$Select = "",
    [string]$SelectKind = "Pod",
    [string]$Size = "1080x600",
    [int]$Warm = 2,
    [string]$Exe = "D:\projects\cairn\target\debug\cairn-app.exe",
    [switch]$Maximized,
    [switch]$MaximizeAfter,
    [switch]$DpiAware,
    [string]$DebugLog = "",
    [int]$Scroll = 0,
    [string]$Connect = "demo"
)

Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class Win32Shot {
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hwnd, IntPtr hdc, uint flags);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hwnd, int cmd);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, int data, uint extra);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
}
"@

# Without this the process is DPI-virtualised: GetWindowRect and PrintWindow
# report/capture only 1/scale of the real window (e.g. 1550x830 for a
# 1938x1038 maximized window at 125%), which hides layout gaps.
if ($DpiAware) { [Win32Shot]::SetProcessDPIAware() | Out-Null }

Get-Process cairn-app -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 500

# An empty value makes the app take its default (maximized) window path, which
# is what a user gets when double-clicking the exe without any env overrides.
if ($Maximized) { $env:CAIRN_WINDOW = "" } else { $env:CAIRN_WINDOW = $Size }
$env:CAIRN_PANE = $Pane
# Screenshots document the UI, not the machine: pin the simulated cluster so a
# box with a real kubeconfig does not photograph someone's production objects.
# Pass -Connect "" to photograph the disconnected state instead.
if ($Connect) {
    $env:CAIRN_CONNECT = $Connect
} else {
    # Empty is equivalent to unset: the app treats a blank value as "not given".
    $env:CAIRN_CONNECT = ""
}
# Column preferences persist, and a screenshot run must not read or rewrite the
# operator's own file.
$env:CAIRN_CONFIG_DIR = "D:\projects\cairn\.screens\config"
# An empty CAIRN_SELECT would match the first resource and open the detail
# drawer in the screenshot, so use a value that deliberately matches nothing.
$env:CAIRN_SELECT = if ($Select) { $Select } else { "__no_match__" }
$env:CAIRN_SELECT_KIND = $SelectKind

# Start-Process builds a case-insensitive environment dictionary; a shell that
# carries both HTTPS_PROXY and https_proxy makes it throw before the app starts.
foreach ($dupe in 'http_proxy', 'https_proxy', 'no_proxy') {
    if (Test-Path "Env:$dupe") { Remove-Item "Env:$dupe" -ErrorAction SilentlyContinue }
}

$startArgs = @{ FilePath = $Exe; PassThru = $true }
if ($DebugLog) { $startArgs.RedirectStandardError = $DebugLog }
$p = Start-Process @startArgs
for ($i = 0; $i -lt 30; $i++) {
    Start-Sleep -Milliseconds 300
    $p.Refresh()
    if ($p.MainWindowHandle -ne 0) { break }
}
Start-Sleep -Seconds $Warm
$p.Refresh()
$hwnd = $p.MainWindowHandle
if ($hwnd -eq 0) { Write-Output "no window"; exit 1 }

# SW_RESTORE is only for the fixed-size screenshot path; -Maximized must keep
# the window in the state the user actually sees. -MaximizeAfter reproduces a
# user clicking the maximize button after the window has already rendered.
if ($MaximizeAfter) { [Win32Shot]::ShowWindow($hwnd, 3) | Out-Null }
elseif (-not $Maximized) { [Win32Shot]::ShowWindow($hwnd, 9) | Out-Null }
[Win32Shot]::SetForegroundWindow($hwnd) | Out-Null
Start-Sleep -Milliseconds 800

$rect = New-Object Win32Shot+RECT
[Win32Shot]::GetWindowRect($hwnd, [ref]$rect) | Out-Null
$w = $rect.Right - $rect.Left
$h = $rect.Bottom - $rect.Top

if ($Scroll -ne 0) {
    # Move the pointer over the drawer and wheel; GPUI handles the wheel on the
    # hovered scroll container, just like a user.
    [Win32Shot]::SetCursorPos($rect.Right - 100, $rect.Top + [int]($h * 0.65)) | Out-Null
    Start-Sleep -Milliseconds 250
    for ($i = 0; $i -lt [Math]::Abs($Scroll); $i++) {
        $delta = if ($Scroll -gt 0) { -120 } else { 120 }
        [Win32Shot]::mouse_event(0x0800, 0, 0, $delta, 0)
        Start-Sleep -Milliseconds 70
    }
    Start-Sleep -Milliseconds 800
}

$bmp = New-Object System.Drawing.Bitmap $w, $h
$g = [System.Drawing.Graphics]::FromImage($bmp)
$hdc = $g.GetHdc()
[Win32Shot]::PrintWindow($hwnd, $hdc, 2) | Out-Null
$g.ReleaseHdc($hdc)
$g.Dispose()

$dir = "D:\projects\cairn\.screens"
if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Path $dir -Force | Out-Null }
$out = Join-Path $dir ($Name + ".png")
$bmp.Save($out, [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()

Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
Write-Output ("saved " + $out + " " + $w + "x" + $h)
