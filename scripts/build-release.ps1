# Build dist/Cairn.exe with a profile that finishes on this machine.
#
# Why this script exists instead of a plain `cargo build --release`:
#
#   1. The repo's [profile.release] uses lto = "thin", codegen-units = 4 and
#      opt-level = 3. GPUI plus the gpui-kit/component crates make cairn-app the
#      single heaviest crate in the tree; at 4 codegen units the backend spends
#      most of its wall clock in a handful of giant, barely-parallel jobs, and
#      thin-LTO then re-reads all of their bitcode. On a warm cache that is
#      minutes; on a cold machine it can be an hour.
#   2. Those knobs are overridable by environment variable, so this script can
#      trade a few percent of runtime for a build that actually lands without
#      editing Cargo.toml (other people's builds stay bit-identical).
#   3. Every .rcgu.o write in target/ is also a candidate for on-access AV
#      scanning. The script prints the exclusion commands rather than running
#      them, because they need an elevated shell and are a machine-wide policy
#      change, not a repo decision.
#
# The package is `cairn-app` and declares no [[bin]] override, so cargo writes
# target\release\cairn-app.exe. The shipped name is Cairn.exe; the copy at the
# end is what makes the two the same file.
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1
#   powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1 -Lto $true
#
# -Lto $true restores the repo's thin-LTO settings when you want a shippable
# binary and can afford the wait.

param(
    [bool]$Lto = $false,
    [int]$Jobs = 4,
    [switch]$NoDist,
    # Remove every local artifact except the newest release. Only use it once
    # the versions being removed have been published: this machine then stops
    # being their only copy.
    [switch]$PruneOld
)

$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')

# A machine that only produces release builds has nothing to gain from
# incremental state, and its debug cache can reach several gigabytes. Set it
# before cargo runs; the release profile is not incremental by default, but
# build scripts and the dev profile still would be.
$env:CARGO_INCREMENTAL = '0'
$root = (Get-Location).Path

# Files left behind by the write-latency diagnostics (_probe*.txt, .build-app.log).
# Harmless, but they should not survive into a release tree.
Get-ChildItem -Path $root -Filter '_probe*' -File -ErrorAction SilentlyContinue |
    Remove-Item -Force -ErrorAction SilentlyContinue
Get-ChildItem -Path (Join-Path $root 'target') -Filter '_probe*' -File -ErrorAction SilentlyContinue |
    Remove-Item -Force -ErrorAction SilentlyContinue
Get-ChildItem -Path (Join-Path $root 'target') -Filter '_p*.txt' -File -ErrorAction SilentlyContinue |
    Remove-Item -Force -ErrorAction SilentlyContinue
Remove-Item (Join-Path $root '.build-app.log') -Force -ErrorAction SilentlyContinue

# GCC's helpers must resolve to MinGW-w64, same as scripts/build.sh does for the
# bash path; otherwise the `ring`/`rustix` C shims fail to link.
$mingw = 'D:\toolchain\mingw64\bin'
if (Test-Path $mingw) {
    $env:PATH = "$mingw;$env:PATH"
    Write-Host "toolchain: $mingw"
} else {
    Write-Warning "MinGW not found at $mingw - C dependencies may fail to build"
}

# fxc.exe (Windows SDK) is a hard requirement for a release build. gpui compiles
# its HLSL at build time when debug assertions are off, and that is the only
# shape of binary that starts on another machine: the debug-assertions variant
# reads the shader source from this machine's cargo registry at startup, so it
# opens a window here and fails with "Creating DirectX renderer" everywhere
# else. Fail loudly rather than build something that cannot ship.
if (-not $env:GPUI_FXC_PATH -or -not (Test-Path $env:GPUI_FXC_PATH)) {
    $fxc = $null
    # `where.exe` writes its "not found" notice to stderr, and under
    # $ErrorActionPreference = 'Stop' PowerShell turns any native stderr output
    # into a terminating NativeCommandError. Probing must not be able to abort
    # the script, or the fallbacks below would be unreachable on exactly the
    # machines they exist for.
    $probe = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $onPath = & where.exe fxc.exe 2>$null | Select-Object -First 1
    } catch {
        $onPath = $null
    } finally {
        $ErrorActionPreference = $probe
    }
    if ($onPath -and (Test-Path $onPath)) {
        $fxc = $onPath
    } elseif (Test-Path 'D:\toolchain\fxc\fxc.exe') {
        $fxc = 'D:\toolchain\fxc\fxc.exe'
    } else {
        $kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
        if (Test-Path $kits) {
            $fxc = Get-ChildItem -Path $kits -Filter 'fxc.exe' -Recurse -ErrorAction SilentlyContinue |
                Where-Object { $_.FullName -match '\\x64\\' } |
                Sort-Object FullName -Descending |
                Select-Object -First 1 -ExpandProperty FullName
        }
    }
    if (-not $fxc) {
        Write-Host ''
        Write-Host 'fxc.exe was not found. A release build needs it to precompile' -ForegroundColor Red
        Write-Host 'gpui''s HLSL shaders; without it the exe only runs on this machine.' -ForegroundColor Red
        Write-Host 'Install the Windows SDK, or point GPUI_FXC_PATH at an existing copy.'
        exit 1
    }
    $env:GPUI_FXC_PATH = $fxc
}
Write-Host "shaders: $env:GPUI_FXC_PATH"

if ($Lto) {
    $env:CARGO_PROFILE_RELEASE_LTO = 'thin'
    $env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = '4'
    $env:CARGO_PROFILE_RELEASE_OPT_LEVEL = '3'
    Write-Host 'profile: repo default (thin LTO, 4 CGUs, opt 3) - expect a long build'
} else {
    # 16 units keeps every backend busy on a 4-8 core box and shrinks each unit
    # enough that a single pathological function cannot serialize the build.
    # opt-level 2 is what most release Rust ships as anyway.
    $env:CARGO_PROFILE_RELEASE_LTO = 'false'
    $env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = '16'
    $env:CARGO_PROFILE_RELEASE_OPT_LEVEL = '2'
    Write-Host 'profile: fast (no LTO, 16 CGUs, opt 2)'
}
Write-Host "jobs: $Jobs"

Write-Host ''
Write-Host 'If this build still crawls, add on-access scan exclusions for the repo'
Write-Host '(elevated PowerShell, once per machine):'
Write-Host "  Add-MpPreference -ExclusionPath '$root'"
Write-Host "  Add-MpPreference -ExclusionProcess 'rustc.exe'"
Write-Host ''

$start = Get-Date
& cargo build --release -p cairn-app -j $Jobs
$code = $LASTEXITCODE
$elapsed = (Get-Date) - $start

if ($code -ne 0) {
    Write-Host ''
    Write-Host "BUILD FAILED (exit $code) after $([int]$elapsed.TotalSeconds)s" -ForegroundColor Red
    exit $code
}

$candidates = @(
    (Join-Path $root 'target\release\cairn-app.exe'),
    (Join-Path $root 'target\release\Cairn.exe')
)
$built = $candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $built) {
    Write-Host 'cargo reported success but no executable was found. Looked for:' -ForegroundColor Red
    $candidates | ForEach-Object { Write-Host "  $_" }
    exit 1
}
$size = [math]::Round((Get-Item $built).Length / 1MB, 1)
Write-Host ''
Write-Host "built in $([int]$elapsed.TotalMinutes)m $($elapsed.Seconds)s  ->  $built ($size MB)" -ForegroundColor Green

Write-Host ''
Write-Host 'verifying the built executable starts and carries its manifest...'
& (Join-Path $PSScriptRoot 'verify-windows-exe.ps1') -Path $built

if (-not $NoDist) {
    $dist = Join-Path $root 'dist'
    New-Item -ItemType Directory -Force -Path $dist | Out-Null
    Copy-Item $built (Join-Path $dist 'Cairn.exe') -Force
    Write-Host "copied to dist\Cairn.exe ($size MB)"

    # `extensions/` is the source of truth and `dist/extensions/` is what the
    # installer copies. They drifted once already (a shipped manifest without
    # the panel the code declared); syncing beats remembering.
    $srcExt = Join-Path $root 'extensions'
    $dstExt = Join-Path $dist 'extensions'
    New-Item -ItemType Directory -Force -Path $dstExt | Out-Null
    Get-ChildItem -Path $srcExt -Filter '*.json' -File | ForEach-Object {
        Copy-Item $_.FullName (Join-Path $dstExt $_.Name) -Force
    }

    # The sandboxed example is the only shipped component that proves the WASM
    # loader, and it can only be trusted by pinning its hash: WebAssembly has no
    # Authenticode. Build it here so the pin and the bytes are always the same
    # pair - a stale trust.json would ship a component that refuses to load.
    $wasmPkg = Join-Path $root 'examples\wasm-component'
    $wasmTarget = Join-Path $root 'target\wasm-guest'
    & cargo build --release --target wasm32-unknown-unknown `
        --manifest-path (Join-Path $wasmPkg 'Cargo.toml') --target-dir $wasmTarget
    if ($LASTEXITCODE -ne 0) {
        throw "the WASM example did not build; run 'rustup target add wasm32-unknown-unknown'"
    }
    $wasmDir = Join-Path $dist 'extensions\acme.wasm-hello'
    New-Item -ItemType Directory -Force -Path $wasmDir | Out-Null
    Copy-Item (Join-Path $wasmPkg 'manifest.json') (Join-Path $wasmDir 'manifest.json') -Force
    Copy-Item (Join-Path $wasmTarget 'wasm32-unknown-unknown\release\cairn_wasm_hello.wasm') `
        (Join-Path $wasmDir 'component.wasm') -Force
    $pin = (Get-FileHash (Join-Path $wasmDir 'component.wasm') -Algorithm SHA256).Hash.ToLower()
    $trust = @{ sha256 = @($pin) } | ConvertTo-Json
    # -Encoding utf8 in Windows PowerShell 5 writes a BOM, and a BOM in front of
    # a JSON object is a syntax error for the parser reading it. Write the bytes
    # explicitly as UTF-8 without one so the policy file is readable by anything.
    $trustPath = Join-Path $dist 'extensions\trust.json'
    [System.IO.File]::WriteAllText($trustPath, $trust, (New-Object System.Text.UTF8Encoding($false)))
    Write-Host "pinned acme.wasm-hello at $pin"

    # docs/AI.md treats a dist/ that holds only Cairn.exe as a packaging defect,
    # not a degraded-but-acceptable state: the AI pane needs the bundled
    # interpreter, and the extensions directory is what the loader discovers.
    foreach ($required in @('runtime', 'extensions')) {
        $path = Join-Path $dist $required
        if (-not (Test-Path $path)) {
            Write-Warning "dist\$required is missing - the shipped tree is incomplete"
        }
    }

    if ($PruneOld) {
        & (Join-Path $PSScriptRoot 'prune-releases.ps1')
    }
}
