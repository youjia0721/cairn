# Remove release artifacts that are older than the newest N versions.
#
# `dist/release` is not source control: once a build is published, the GitHub
# release is the copy that matters, and keeping every version locally only
# spends disk. This script keeps the newest versions by file time and removes the
# rest, so a build machine cannot silently accumulate years of installers.
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File scripts\prune-releases.ps1 -WhatIf
#   powershell -ExecutionPolicy Bypass -File scripts\prune-releases.ps1 -Keep 2
#
# Run it after the versions being removed are published. `-WhatIf` prints the
# plan and deletes nothing.

[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [string]$Dist = (Join-Path $PSScriptRoot '..\dist\release'),
    [int]$Keep = 2
)

if ($Keep -lt 1) {
    throw "-Keep must be at least 1: the newest build is still needed."
}
if (-not (Test-Path $Dist)) {
    throw "no release directory at $Dist"
}

$pattern = '^Cairn-(?<version>.+)-windows-x64-(?:portable\.zip|setup\.exe)$'
$files = Get-ChildItem -Path $Dist -File |
    Where-Object { $_.Name -match $pattern }

$versions = $files |
    Group-Object { [regex]::Match($_.Name, $pattern).Groups['version'].Value } |
    Sort-Object { ($_.Group | Measure-Object LastWriteTime -Maximum).Maximum } -Descending

# Not `$keep`: shell variable names are case-insensitive, and assigning an
# array to the [int]-constrained parameter of the same name throws.
$keepVersions = @($versions | Select-Object -First $Keep)
$dropVersions = @($versions | Select-Object -Skip $Keep)

Write-Host "keeping: $(($keepVersions | ForEach-Object { $_.Name }) -join ', ')"
if ($dropVersions.Count -eq 0) {
    Write-Host 'nothing to prune'
    exit 0
}

$freed = 0
foreach ($version in $dropVersions) {
    foreach ($file in $version.Group) {
        Write-Host ("  - {0} ({1:N0} MiB)" -f $file.Name, ($file.Length / 1MB))
        if ($PSCmdlet.ShouldProcess($file.FullName, 'remove')) {
            Remove-Item $file.FullName -Force
            $freed += $file.Length
        }
    }
}

if ($WhatIfPreference) {
    Write-Host 'dry run: nothing was deleted'
} else {
    Write-Host ("reclaimed {0:N0} MiB" -f ($freed / 1MB))
}
