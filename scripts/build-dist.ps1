#requires -Version 5.1
<#
P3d distribution builder for room-watch (portable/green directory + zip).
ASCII-only on purpose: Windows PowerShell 5.1 reads BOM-less scripts in ANSI.

Output:
  ..\dist\room-watch-0.2.11-win-x64\            (stage dir, with sha256.txt)
  ..\dist\room-watch-0.2.11-win-x64.zip         (unless -SkipZip)

Usage (from anywhere):
  powershell -NoProfile -ExecutionPolicy Bypass -File rw\scripts\build-dist.ps1
Optional:
  -FFmpegPath <path to ffmpeg.exe>   default: where.exe ffmpeg / PATH lookup
  -OrtDir <dir with onnxruntime.dll> default: dirname of ORT_DYLIB_PATH, else D:\Rust\onnxruntime
  -SkipBuild                         reuse existing release binaries and ui\dist
  -SkipZip                           only produce the stage directory
#>
param(
    [string]$FFmpegPath = "",
    [string]$OrtDir = "",
    [switch]$SkipBuild,
    [switch]$SkipZip
)

$ErrorActionPreference = "Stop"
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$rwRoot = Split-Path -Parent $scriptDir
$projRoot = Split-Path -Parent $rwRoot
$distRoot = Join-Path $projRoot "dist"
$appName = "room-watch-0.2.11-win-x64"
$stage = Join-Path $distRoot $appName
$zipPath = Join-Path $distRoot ($appName + ".zip")

function Fail([string]$msg) { Write-Error $msg; exit 1 }
function Step([string]$msg) { Write-Host ("[build-dist] " + $msg) }

# ---- tools ----
$cargoCmd = Get-Command cargo.exe -ErrorAction SilentlyContinue
if ($null -eq $cargoCmd) { $cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue }
if ($null -eq $cargoCmd) { Fail "cargo not found in PATH (set RUSTUP_HOME/CARGO_HOME and add D:\Rust\cargo\bin)" }

$npmCmd = Get-Command npm.cmd -ErrorAction SilentlyContinue
if ($null -eq $npmCmd) { $npmCmd = Get-Command npm -ErrorAction SilentlyContinue }
if ($null -eq $npmCmd) { Fail "npm not found in PATH" }

if (-not $SkipBuild) {
    Step "ui: npm run build"
    Push-Location (Join-Path $rwRoot "ui")
    try {
        & $npmCmd.Source run build
        if ($LASTEXITCODE -ne 0) { Fail ("npm run build failed, exit=" + $LASTEXITCODE) }
    } finally { Pop-Location }

    Step "cargo build release rw-app (LTO off, codegen-units=16, -j 1)"
    $env:CARGO_PROFILE_RELEASE_LTO = "false"
    $env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "16"
    Push-Location $rwRoot
    try {
        & $cargoCmd.Source build --release -p rw-app -j 1
        if ($LASTEXITCODE -ne 0) { Fail ("cargo build rw-app failed, exit=" + $LASTEXITCODE) }
        Step "cargo build release cli bins"
        & $cargoCmd.Source build --release --bin rw-agent-cli --bin rw-core-cli --bin rw-aux-cli --bin rw-media-cli --bin rw-vision-cli
        if ($LASTEXITCODE -ne 0) { Fail ("cargo build cli bins failed, exit=" + $LASTEXITCODE) }
    } finally {
        Pop-Location
        Remove-Item Env:CARGO_PROFILE_RELEASE_LTO -ErrorAction SilentlyContinue
        Remove-Item Env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS -ErrorAction SilentlyContinue
    }
}

# ---- resolve target dir via cargo metadata (honours rw\.cargo\config.toml) ----
Push-Location $rwRoot
try {
    $metaRaw = & $cargoCmd.Source metadata --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { Fail "cargo metadata failed" }
    $meta = ($metaRaw -join "`n") | ConvertFrom-Json
} finally { Pop-Location }
$relDir = Join-Path ([string]$meta.target_directory) "release"
if (-not (Test-Path -LiteralPath $relDir)) { Fail ("release dir missing: " + $relDir) }

# ---- ffmpeg source ----
if ([string]::IsNullOrWhiteSpace($FFmpegPath)) {
    $ffCmd = Get-Command ffmpeg.exe -ErrorAction SilentlyContinue
    if ($null -ne $ffCmd) {
        $FFmpegPath = $ffCmd.Source
    } else {
        $whereOut = & where.exe ffmpeg.exe 2>$null
        if ($LASTEXITCODE -eq 0 -and $whereOut) { $FFmpegPath = ([string]($whereOut | Select-Object -First 1)).Trim() }
    }
}
if ([string]::IsNullOrWhiteSpace($FFmpegPath) -or -not (Test-Path -LiteralPath $FFmpegPath)) {
    Fail "ffmpeg.exe not found; pass -FFmpegPath <file>"
}

# ---- ORT dir ----
if ([string]::IsNullOrWhiteSpace($OrtDir)) {
    if (-not [string]::IsNullOrWhiteSpace($env:ORT_DYLIB_PATH)) {
        $OrtDir = Split-Path -Parent $env:ORT_DYLIB_PATH
    } else {
        $OrtDir = "D:\Rust\onnxruntime"
    }
}
$ortDll = Join-Path $OrtDir "onnxruntime.dll"
if (-not (Test-Path -LiteralPath $ortDll)) { Fail ("onnxruntime.dll not found under " + $OrtDir) }

# ---- stage ----
if (Test-Path -LiteralPath $stage) {
    # Safety: a stage dir may be a user's running deployment with config/data/var.
    # Never wipe runtime data silently; fail and let the user move it away first.
    $runtimePresent = @()
    foreach ($m in @("config.local.yaml", "data", "var")) {
        if (Test-Path -LiteralPath (Join-Path $stage $m)) { $runtimePresent += $m }
    }
    if ($runtimePresent.Count -gt 0) {
        Fail ("refusing to wipe staging dir with runtime data (" + ($runtimePresent -join ", ") + "): " + $stage)
    }
    Remove-Item -LiteralPath $stage -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $stage | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $stage "models") | Out-Null

$exes = @("rw-app.exe", "rw-agent-cli.exe", "rw-core-cli.exe", "rw-aux-cli.exe", "rw-media-cli.exe", "rw-vision-cli.exe")
foreach ($e in $exes) {
    $src = Join-Path $relDir $e
    if (-not (Test-Path -LiteralPath $src)) { Fail ("missing binary: " + $src) }
    Copy-Item -LiteralPath $src -Destination (Join-Path $stage $e) -Force
}

# rw-app dynamically imports WebView2Loader.dll (GNU toolchain links it dynamically);
# cargo places it next to the release binaries.
$wv2 = Join-Path $relDir "WebView2Loader.dll"
if (-not (Test-Path -LiteralPath $wv2)) { Fail ("missing WebView2Loader.dll next to release binaries: " + $wv2) }
Copy-Item -LiteralPath $wv2 -Destination (Join-Path $stage "WebView2Loader.dll") -Force

Copy-Item -LiteralPath $ortDll -Destination (Join-Path $stage "onnxruntime.dll") -Force
$ortShared = Join-Path $OrtDir "onnxruntime_providers_shared.dll"
if (Test-Path -LiteralPath $ortShared) { Copy-Item -LiteralPath $ortShared -Destination (Join-Path $stage "onnxruntime_providers_shared.dll") -Force }

Copy-Item -LiteralPath $FFmpegPath -Destination (Join-Path $stage "ffmpeg.exe") -Force

$modelsDir = Join-Path $rwRoot "models"
$models = @("det_10g.onnx", "det_500m.onnx", "w600k_r50.onnx", "w600k_mbf.onnx", "yolov8n.onnx")
foreach ($m in $models) {
    $src = Join-Path $modelsDir $m
    if (-not (Test-Path -LiteralPath $src)) { Fail ("missing model: " + $src) }
    Copy-Item -LiteralPath $src -Destination (Join-Path (Join-Path $stage "models") $m) -Force
}

$cfgSrc = Join-Path (Join-Path $rwRoot "rw-app") "default-config.yaml"
if (-not (Test-Path -LiteralPath $cfgSrc)) { Fail ("missing default config: " + $cfgSrc) }
Copy-Item -LiteralPath $cfgSrc -Destination (Join-Path $stage "config.yaml") -Force

# usage doc: ASCII-named source, Chinese target name built from code points
$usageName = [string]([char]0x4F7F) + [string]([char]0x7528) + [string]([char]0x8BF4) + [string]([char]0x660E) + ".md"
$usageSrc = Join-Path $scriptDir "USAGE.md"
if (-not (Test-Path -LiteralPath $usageSrc)) { Fail ("missing usage doc: " + $usageSrc) }
Copy-Item -LiteralPath $usageSrc -Destination (Join-Path $stage $usageName) -Force

# ---- sha256.txt ----
$shaPath = Join-Path $stage "sha256.txt"
$stageFull = (Resolve-Path -LiteralPath $stage).Path
$files = Get-ChildItem -LiteralPath $stage -Recurse -File | Where-Object { $_.Name -ne "sha256.txt" } | Sort-Object FullName
$lines = New-Object System.Collections.Generic.List[string]
foreach ($f in $files) {
    $h = (Get-FileHash -LiteralPath $f.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    $rel = $f.FullName.Substring($stageFull.Length).TrimStart('\').Replace('\', '/')
    $lines.Add($h + "  " + $rel)
}
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllLines($shaPath, $lines, $utf8NoBom)

# ---- zip ----
if (-not $SkipZip) {
    if (Test-Path -LiteralPath $zipPath) { Remove-Item -LiteralPath $zipPath -Force }
    $zipOk = $false
    $tarExe = Join-Path $env:SystemRoot "System32\tar.exe"
    if (Test-Path -LiteralPath $tarExe) {
        Step "zip with tar.exe"
        & $tarExe -a -c -f $zipPath -C $distRoot $appName
        if ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath $zipPath)) { $zipOk = $true }
    }
    if (-not $zipOk) {
        Step "zip with Compress-Archive"
        Compress-Archive -Path $stage -DestinationPath $zipPath -Force
        if (-not (Test-Path -LiteralPath $zipPath)) { Fail "zip creation failed" }
    }
}

# ---- summary ----
$total = [int64]0
$all = Get-ChildItem -LiteralPath $stage -Recurse -File | Sort-Object FullName
foreach ($f in $all) {
    $total += $f.Length
    Write-Host ("{0,13}  {1}" -f $f.Length, $f.FullName.Substring($stageFull.Length).TrimStart('\'))
}
Write-Host ("total bytes: " + $total)
if (Test-Path -LiteralPath $zipPath) {
    Write-Host ("zip: " + $zipPath + " (" + (Get-Item -LiteralPath $zipPath).Length + " bytes)")
}
Step "done"
