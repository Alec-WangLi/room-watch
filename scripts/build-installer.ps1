#requires -Version 5.1
<#
F2b installer builder for room-watch (NSIS, per-user install, no admin).
ASCII-only on purpose: Windows PowerShell 5.1 reads BOM-less scripts in ANSI.

Builds dist\room-watch-<Version>-setup.exe from dist\room-watch-<Version>-win-x64.

Usage (from anywhere):
  powershell -NoProfile -ExecutionPolicy Bypass -File rw\scripts\build-installer.ps1
Optional:
  -Version <x.y.z>   default 0.2.11
  -Stage <dir>       default <repo>\dist\room-watch-<Version>-win-x64
  -NsisDir <dir>     default D:\Rust\nsis (must contain makensis.exe)
  -OutFile <file>    default <repo>\dist\room-watch-<Version>-setup.exe
  -SkipChecks        skip staging-directory validation (18 files / no runtime data)
#>
param(
    [string]$Version = "0.2.11",
    [string]$Stage = "",
    [string]$NsisDir = "D:\Rust\nsis",
    [string]$OutFile = "",
    [switch]$SkipChecks
)

$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$rwRoot = Split-Path -Parent $scriptDir
$projRoot = Split-Path -Parent $rwRoot
$distRoot = Join-Path $projRoot "dist"
$nsiPath = Join-Path (Join-Path $scriptDir "installer") "room-watch.nsi"

if ([string]::IsNullOrWhiteSpace($Stage)) { $Stage = Join-Path $distRoot ("room-watch-" + $Version + "-win-x64") }
if ([string]::IsNullOrWhiteSpace($OutFile)) { $OutFile = Join-Path $distRoot ("room-watch-" + $Version + "-setup.exe") }
if (-not [System.IO.Path]::IsPathRooted($Stage)) { $Stage = Join-Path $projRoot $Stage }
if (-not [System.IO.Path]::IsPathRooted($OutFile)) { $OutFile = Join-Path $projRoot $OutFile }
if (-not [System.IO.Path]::IsPathRooted($NsisDir)) { $NsisDir = Join-Path $projRoot $NsisDir }

function Fail([string]$msg) { Write-Error $msg; exit 1 }
function Step([string]$msg) { Write-Host ("[build-installer] " + $msg) }

# ---- NSIS tool ----
$makensis = Join-Path $NsisDir "makensis.exe"
if (-not (Test-Path -LiteralPath $makensis)) {
    Fail ("makensis.exe not found: " + $makensis + " (download NSIS portable zip to D:\Rust\nsis)")
}
if (-not (Test-Path -LiteralPath $nsiPath)) { Fail ("installer script missing: " + $nsiPath) }

# ---- stage checks ----
if (-not $SkipChecks) {
    $stageResolved = Resolve-Path -LiteralPath $Stage -ErrorAction SilentlyContinue
    if ($null -eq $stageResolved) { Fail ("stage directory not found: " + $Stage) }
    $Stage = $stageResolved.Path

    $forbidden = @("config.local.yaml", "data", "var", "installed.flag")
    foreach ($f in $forbidden) {
        if (Test-Path -LiteralPath (Join-Path $Stage $f)) {
            Fail ("stage must not contain runtime data/flag: " + $f)
        }
    }

    $usageName = [string]([char]0x4F7F) + [string]([char]0x7528) + [string]([char]0x8BF4) + [string]([char]0x660E) + ".md"
    $expected = @(
        "rw-app.exe", "rw-agent-cli.exe", "rw-core-cli.exe", "rw-aux-cli.exe", "rw-media-cli.exe", "rw-vision-cli.exe",
        "WebView2Loader.dll", "onnxruntime.dll", "onnxruntime_providers_shared.dll", "ffmpeg.exe",
        "config.yaml", "sha256.txt",
        "models\det_10g.onnx", "models\det_500m.onnx", "models\w600k_r50.onnx", "models\w600k_mbf.onnx", "models\yolov8n.onnx",
        $usageName
    )
    foreach ($rel in $expected) {
        if (-not (Test-Path -LiteralPath (Join-Path $Stage $rel))) { Fail ("stage is missing: " + $rel) }
    }
    $all = @(Get-ChildItem -LiteralPath $Stage -Recurse -File)
    if ($all.Count -ne $expected.Count) {
        Fail ("stage file count mismatch: expected " + $expected.Count + ", found " + $all.Count)
    }
    Step ("stage ok: " + $Stage + " (" + $all.Count + " files)")
} else {
    $Stage = (Resolve-Path -LiteralPath $Stage -ErrorAction Stop).Path
}

# ---- estimated size (KB) for the Uninstall registry value ----
$totalBytes = [int64]0
foreach ($f in (Get-ChildItem -LiteralPath $Stage -Recurse -File)) { $totalBytes += $f.Length }
$kb = [int64](($totalBytes + 1023) / 1024)

# ---- output: compile to an ASCII temp path, then move (avoids non-ASCII OutFile issues) ----
$outFull = [System.IO.Path]::GetFullPath($OutFile)
$outDir = Split-Path -Parent $outFull
if (-not (Test-Path -LiteralPath $outDir)) { New-Item -ItemType Directory -Force -Path $outDir | Out-Null }
$tmpOut = Join-Path $env:TEMP ("room-watch-" + $Version + "-setup-" + $PID + ".exe")
if (Test-Path -LiteralPath $tmpOut) { Remove-Item -LiteralPath $tmpOut -Force }

$argLine = '/DVERSION=' + $Version +
    ' /DSTAGE="' + $Stage + '"' +
    ' /DOUTFILE="' + $tmpOut + '"' +
    ' /DAPP_SIZE_KB=' + $kb +
    ' "' + $nsiPath + '"'

Step ("makensis " + $argLine)
$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = $makensis
$psi.Arguments = $argLine
$psi.UseShellExecute = $false
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
$psi.CreateNoWindow = $true
$psi.WorkingDirectory = $scriptDir
$psi.StandardOutputEncoding = [System.Text.Encoding]::UTF8
$psi.StandardErrorEncoding = [System.Text.Encoding]::UTF8
$proc = [System.Diagnostics.Process]::Start($psi)
$stdout = $proc.StandardOutput.ReadToEnd()
$stderr = $proc.StandardError.ReadToEnd()
$proc.WaitForExit()

if ($proc.ExitCode -ne 0 -or -not (Test-Path -LiteralPath $tmpOut)) {
    Write-Host "---- makensis stdout (tail) ----"
    if ($stdout) { ($stdout -split "`r?`n") | Select-Object -Last 15 | ForEach-Object { Write-Host $_ } }
    Write-Host "---- makensis stderr (tail) ----"
    if ($stderr) { ($stderr -split "`r?`n") | Select-Object -Last 15 | ForEach-Object { Write-Host $_ } }
    if (Test-Path -LiteralPath $tmpOut) { Remove-Item -LiteralPath $tmpOut -Force -ErrorAction SilentlyContinue }
    Fail ("makensis failed, exit=" + $proc.ExitCode)
}

if (Test-Path -LiteralPath $outFull) { Remove-Item -LiteralPath $outFull -Force }
Move-Item -LiteralPath $tmpOut -Destination $outFull -Force

$outItem = Get-Item -LiteralPath $outFull
$hash = (Get-FileHash -LiteralPath $outFull -Algorithm SHA256).Hash.ToLowerInvariant()
$shaFile = $outFull + ".sha256"
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($shaFile, ($hash + "  " + $outItem.Name + "`n"), $utf8NoBom)

Step ("setup: " + $outFull)
Step ("size: " + $outItem.Length + " bytes")
Step ("sha256: " + $hash)
Step ("sha256 file: " + $shaFile)
exit 0
