# Verify a built Windows executable can start and carries its app manifest.
#
# Loader failures happen before `main`, so the process prints nothing and the
# exit code is a status such as 0xC0000139 (STATUS_ENTRYPOINT_NOT_FOUND). The
# script turns that into an actionable error and also checks the embedded
# Common Controls v6 dependency that `gpui-pre-windows` needs for
# `TaskDialogIndirect` (without it the loader binds legacy comctl32 and fails
# with the same 0xC0000139 before any code runs).
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File scripts\verify-windows-exe.ps1 -Path dist\Cairn.exe

param(
    [Parameter(Mandatory = $true)]
    [string]$Path,
    [string]$ExpectedVersion = '',
    [int]$TimeoutSeconds = 20,
    [switch]$RequireSignature
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$exe = (Resolve-Path -LiteralPath $Path).Path
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
    throw "executable not found: $Path"
}

if (-not $ExpectedVersion) {
    $cargoToml = Get-Content (Join-Path $root 'Cargo.toml') -Raw
    $match = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
    if (-not $match.Success) {
        throw 'could not read the workspace version from Cargo.toml'
    }
    $ExpectedVersion = $match.Groups[1].Value
}

# The manifest is UTF-8 XML embedded as an RT_MANIFEST resource. Reading the
# bytes as ASCII is enough for the dependency identity and avoids depending on
# dumpbin/mt.exe being on PATH.
$manifestOk = $false
$bytes = [IO.File]::ReadAllBytes($exe)
$text = [Text.Encoding]::ASCII.GetString($bytes)
if ($text.Contains('Microsoft.Windows.Common-Controls') -and
    $text.Contains('6595b64144ccf1df') -and
    $text.Contains('6.0.0.0')) {
    $manifestOk = $true
}
if (-not $manifestOk) {
    throw "Cairn.exe has no Common Controls v6 manifest; gpui's TaskDialogIndirect import would fail to load with 0xC0000139 before main runs"
}

$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = $exe
$psi.Arguments = '--version'
$psi.UseShellExecute = $false
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
$psi.CreateNoWindow = $true
$process = New-Object System.Diagnostics.Process
$process.StartInfo = $psi
try {
    if (-not $process.Start()) {
        throw 'could not start Cairn.exe --version'
    }
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit($TimeoutSeconds * 1000)) {
        try { $process.Kill() } catch { }
        throw "Cairn.exe --version did not finish within $TimeoutSeconds s"
    }
    $process.WaitForExit()
    $code = $process.ExitCode
    $stdout = $stdoutTask.GetAwaiter().GetResult()
    $stderr = $stderrTask.GetAwaiter().GetResult()
    if ($code -ne 0) {
        $hex = '0x{0:X8}' -f ($code -band 0xFFFFFFFFL)
        $sys32 = Join-Path $env:SystemRoot 'System32'
        Write-Host "Cairn.exe --version exited with $code ($hex)"
        Write-Host "icuuc.dll in System32: $(Test-Path (Join-Path $sys32 'icuuc.dll'))"
        Write-Host "icu.dll in System32: $(Test-Path (Join-Path $sys32 'icu.dll'))"
        if ($stderr) { Write-Host "stderr: $($stderr.Trim())" }
        throw "Cairn.exe --version failed (exit $code, $hex)"
    }
    $actual = if ($stdout) { $stdout.Trim() } else { '' }
    $wanted = "Cairn $ExpectedVersion"
    if ($actual -ne $wanted) {
        throw "Cairn.exe --version printed '$actual', expected '$wanted' (stderr: $($stderr.Trim()))"
    }
    Write-Host "verified $exe -> $actual (Common Controls v6 manifest present)"
} finally {
    $process.Dispose()
}

if ($RequireSignature) {
    $signature = Get-AuthenticodeSignature -LiteralPath $exe
    if ($signature.Status -ne 'Valid') {
        throw "Authenticode signature check failed for $exe`: $($signature.Status) $($signature.StatusMessage)"
    }
    Write-Host "Authenticode: Valid ($($signature.SignerCertificate.Subject))"
}
