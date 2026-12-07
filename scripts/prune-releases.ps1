# Remove release artifacts older than the newest N versions.
#
# `dist/release` is not source control: once a build is published, the GitHub
# release is the copy that matters, and keeping every version locally only
# spends disk. The policy is one local copy: the newest release. This script
# groups both flat `Cairn-<version>-windows-x64-*` files and `v<version>/`
# directories, keeps the newest N versions by file time and removes the rest.
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File scripts\prune-releases.ps1 -WhatIf
#   powershell -ExecutionPolicy Bypass -File scripts\prune-releases.ps1
#
# Run it after the versions being removed are published. `-WhatIf` prints the
# plan and deletes nothing.

[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [string]$Dist = (Join-Path $PSScriptRoot '..\dist\release'),
    [int]$Keep = 1
)

if ($Keep -lt 1) {
    throw "-Keep must be at least 1: the newest build is still needed."
}
if (-not (Test-Path $Dist)) {
    throw "no release directory at $Dist"
}

$pattern = '^Cairn-(?<version>.+)-windows-x64-(?:portable\.zip|setup\.exe)$'
$groups = @{}

# Flat layout: Cairn-<version>-windows-x64-{setup.exe,portable.zip}.
$flat = @(Get-ChildItem -Path $Dist -File | Where-Object { $_.Name -match $pattern })
foreach ($file in $flat) {
    $version = [regex]::Match($file.Name, $pattern).Groups['version'].Value
    if (-not $groups.ContainsKey($version)) {
        $groups[$version] = [pscustomobject]@{ Version = $version; Files = @(); Dirs = @() }
    }
    $groups[$version].Files += $file
}

# Directory layout: v<version>/Cairn-<version>-windows-x64-{setup.exe,portable.zip}.
foreach ($dir in @(Get-ChildItem -Path $Dist -Directory)) {
    if ($dir.Name -notmatch '^v(?<version>.+)$') { continue }
    $version = $Matches['version']
    $artifacts = @(Get-ChildItem -Path $dir.FullName -Recurse -File |
        Where-Object { $_.Name -match $pattern })
    if ($artifacts.Count -eq 0) { continue }
    if (-not $groups.ContainsKey($version)) {
        $groups[$version] = [pscustomobject]@{ Version = $version; Files = @(); Dirs = @() }
    }
    $groups[$version].Dirs += $dir
}

$versions = @($groups.Values |
    Sort-Object { (($_.Files + $_.Dirs) | Measure-Object LastWriteTime -Maximum).Maximum } -Descending)

$keepVersions = @($versions | Select-Object -First $Keep)
$dropVersions = @($versions | Select-Object -Skip $Keep)

Write-Host "keeping: $(($keepVersions | ForEach-Object { $_.Version }) -join ', ')"
if ($dropVersions.Count -eq 0) {
    Write-Host 'nothing to prune'
    exit 0
}

$freed = 0
foreach ($version in $dropVersions) {
    foreach ($file in $version.Files) {
        Write-Host ("  - {0} ({1:N0} MiB)" -f $file.Name, ($file.Length / 1MB))
        if ($PSCmdlet.ShouldProcess($file.FullName, 'remove')) {
            Remove-Item $file.FullName -Force
            $freed += $file.Length
        }
    }
    foreach ($dir in $version.Dirs) {
        $size = (Get-ChildItem -Path $dir.FullName -Recurse -File |
            Measure-Object Length -Sum).Sum
        Write-Host ("  - {0}/ ({1:N0} MiB)" -f $dir.Name, ($size / 1MB))
        if ($PSCmdlet.ShouldProcess($dir.FullName, 'remove recursively')) {
            Remove-Item $dir.FullName -Recurse -Force
            $freed += $size
        }
    }
}

# The root checksum describes the flat files. Rebuild it when some survive;
# remove it when the flat layout is gone, so it cannot vouch for deleted files.
$sumPath = Join-Path $Dist 'SHA256SUMS.txt'
$remainingFlat = @(Get-ChildItem -Path $Dist -File | Where-Object { $_.Name -match $pattern })
if ($PSCmdlet.ShouldProcess($sumPath, 'refresh or remove')) {
    if ($remainingFlat.Count -gt 0) {
        $lines = $remainingFlat | Sort-Object Name | ForEach-Object {
            "$((Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower())  $($_.Name)"
        }
        Set-Content -Path $sumPath -Value $lines -Encoding ascii
    } elseif (Test-Path $sumPath) {
        Remove-Item $sumPath -Force
    }
}

if ($WhatIfPreference) {
    Write-Host 'dry run: nothing was deleted'
} else {
    Write-Host ("reclaimed {0:N0} MiB" -f ($freed / 1MB))
}
