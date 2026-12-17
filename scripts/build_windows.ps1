# build_windows.ps1 — Chatx Windows desktop build & packaging (native PowerShell).
#
# Runs on a Windows host under Windows PowerShell 5.1+ or PowerShell 7.
# Target: x86_64-pc-windows-msvc (auto-detects VS C++ Build Tools via vswhere)
#
# Produces:  build\windows\chatx-x64-<mode>-windows.zip
#            containing  chatx.exe (GUI app with embedded icon, double-click to launch)
#
# Usage:
#   .\scripts\build_windows.ps1                    # Release (default)
#   .\scripts\build_windows.ps1 -Dev               # Debug build (fast iteration)
#   .\scripts\build_windows.ps1 -Clean             # wipe the target dir first
#
# Pre-reqs:
#   rust, rustup, and VS C++ Build Tools (auto-detected via vswhere)
#   Windows 10+ ships Compress-Archive, so no extra zip tool is needed.
#   Icon is embedded at compile time via winres (app-icon.ico).

[CmdletBinding()]
param(
    [switch]$Release,
    [switch]$Dev,
    [switch]$Clean,
    [string]$Target = "x86_64-pc-windows-msvc"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# ── paths ─────────────────────────────────────────────────────────────────────
$Root   = Split-Path -Parent $PSScriptRoot
$OutDir = Join-Path $Root "build\windows"

$Mode = if ($Dev) { "debug" } else { "release" }
if ($Mode -eq "release") { $Release = $true } else { $Release = $false }

function Say($m) { Write-Host "==> $m" -ForegroundColor Cyan }
function Ok($m)  { Write-Host "    $m" -ForegroundColor Green }
function Err($m) { $m | ForEach-Object { Write-Host $_ -ForegroundColor Red }; exit 1 }

Write-Host ""
Write-Host ("──── chatx Windows build  (target = {0}, {1}) ────" -f $Target, $Mode)

# ── toolchain sanity ───────────────────────────────────────────────────────────
function CmdOnPath($name) { return [bool](Get-Command -Name $name -ErrorAction SilentlyContinue) }

if (-not (CmdOnPath "cargo"))  { Err "cargo not found on PATH. Install Rust: https://rustup.rs" }
if (-not (CmdOnPath "rustup")) { Err "rustup not found on PATH. Install Rust: https://rustup.rs" }

# ── rustup target ──────────────────────────────────────────────────────────────
$installed = (rustup target list --installed) -split "`n" | ForEach-Object { $_.Trim() }
if ($installed -notcontains $Target) {
    Say "rustup target add $Target"
    rustup target add $Target | Out-Null
    if ($LASTEXITCODE -ne 0) { Err "rustup target add failed for $Target" }
}

# ── C toolchain check (MSVC) ───────────────────────────────────────────────────
if (CmdOnPath "link") {
    Ok "MSVC linker found on PATH (link.exe)"
}
else {
    # Auto-detect VS via vswhere and import vcvars64 environment.
    $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    if (-not (Test-Path $vswhere)) {
        Err @"
'link.exe' is not on PATH and vswhere.exe was not found.
  Install "C++ build tools" from Visual Studio Installer.
"@
    }
    $vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $vsPath) {
        Err @"
No Visual Studio instance with C++ Build Tools (VC.Tools.x86.x64) found.
  Install "C++ build tools" from Visual Studio Installer.
"@
    }
    $vcvars = Join-Path $vsPath "VC\Auxiliary\Build\vcvars64.bat"
    if (-not (Test-Path $vcvars)) {
        Err "vcvars64.bat not found at: $vcvars"
    }
    Say "importing MSVC environment from: $vcvars"

    # Run vcvars64.bat in a child cmd, capture the resulting env, import into PowerShell.
    $cmdOut = cmd /c "call `"$vcvars`" && set" 2>$null
    foreach ($line in $cmdOut) {
        if ($line -match "^([^=]+)=(.*)$") {
            $envName  = $Matches[1]
            $envValue = $Matches[2]
            if ($envName -eq "PATH") {
                $env:PATH = $envValue + ";" + $env:PATH
            }
            else {
                Set-Item -Path "env:$envName" -Value $envValue
            }
        }
    }
    if (CmdOnPath "link") {
        Ok "MSVC environment imported (link.exe now on PATH)"
    }
    else {
        Err "Failed to import MSVC environment — link.exe still not found after vcvars64."
    }
}

# ── Vulkan SDK linker path (vulkan-1.lib) ─────────────────────────────────────
# The ggml-vulkan backend (llama.cpp STT) links `vulkan-1.lib`, which
# lives in the Vulkan SDK's Lib dir. The LunarG installer sets VULKAN_SDK but
# does not add its Lib dir to LIB — do that for this build session.
if ($env:VULKAN_SDK) {
    $VkLib = Join-Path $env:VULKAN_SDK "Lib"
    if ((Test-Path $VkLib) -and (@($env:LIB -split ';') -notcontains $VkLib)) {
        $env:LIB = if ($env:LIB) { "$env:LIB;$VkLib" } else { $VkLib }
        Say "LIB += $VkLib (Vulkan SDK)"
    }
}

# ── clean (optional) ───────────────────────────────────────────────────────────
if ($Clean) {
    $td = Join-Path $Root "target\$Target"
    Say "wiping $td"
    if (Test-Path $td) { Remove-Item -Recurse -Force $td }
}

# ── prefetch sherpa-onnx (voice STT/TTS) prebuilt archive ─────────────────────
# chatx-voice links sherpa-onnx-sys; its build.rs requires the matching prebuilt
# archive in SHERPA_ONNX_ARCHIVE_DIR and ERRORS if it is missing (no fallback
# download). Fetch it up-front via the gh-proxy mirror, in parallel byte-slices
# (same strategy as the in-app model downloader in apps/chat/src/models.rs).
# Idempotent: skipped when the archive is already present.
$SherpaVer = $null
$LockPath = Join-Path $Root "Cargo.lock"
if (Test-Path $LockPath) {
    $LockLines = Get-Content $LockPath
    for ($i = 0; $i -lt $LockLines.Count; $i++) {
        if ($LockLines[$i] -match '^name = "sherpa-onnx-sys"') {
            if (($i + 1) -lt $LockLines.Count -and $LockLines[$i + 1] -match '^version = "([^"]+)"') {
                $SherpaVer = $Matches[1]
            }
            break
        }
    }
}
if (-not $SherpaVer) { $SherpaVer = "2.0.3" }
$SherpaDir = $null
$CfgPath = Join-Path $Root ".cargo\config.toml"
if (Test-Path $CfgPath) {
    $CfgMatch = Select-String -Path $CfgPath -Pattern 'SHERPA_ONNX_ARCHIVE_DIR\s*=\s*"(.*)"'
    if ($CfgMatch -and $CfgMatch.Matches.Count -gt 0) { $SherpaDir = $CfgMatch.Matches[0].Groups[1].Value }
}
if (-not $SherpaDir) { $SherpaDir = Join-Path $HOME "Downloads" }
# Windows voice builds link sherpa-onnx in *shared* posture (crates/voice/Cargo.toml:
# the static prebuilt uses the static CRT /MT and clashes with Rust's /MD at link
# time), so the shared archive is the one that must be present.
$SherpaName = "sherpa-onnx-v$SherpaVer-win-x64-shared-MT-Release-lib.tar.bz2"
$SherpaUrl  = "https://gh-proxy.com/https://github.com/k2-fsa/sherpa-onnx/releases/download/v$SherpaVer/$SherpaName"
$SherpaPath = Join-Path $SherpaDir $SherpaName
if (Test-Path $SherpaPath) {
    Ok "sherpa-onnx archive present: $SherpaPath"
} else {
    New-Item -ItemType Directory -Force -Path $SherpaDir | Out-Null
    Say "downloading $SherpaName (8-way parallel, via gh-proxy) -> $SherpaDir"
    $Total = $null
    try {
        $Head = curl.exe -sIL --max-time 30 $SherpaUrl 2>$null
        $Cl = $Head | Select-String -Pattern '(?i)^(content-length):\s*(\d+)' | Select-Object -First 1
        if ($Cl -and $Cl.Matches.Count -gt 0) { $Total = [int64]$Cl.Matches[0].Groups[2].Value }
    } catch { $Total = $null }
    if (-not $Total) {
        Say "(HEAD failed; single-stream fallback)"
        curl.exe -fL --retry 3 --retry-delay 2 -o $SherpaPath $SherpaUrl
        if ($LASTEXITCODE -ne 0) { Remove-Item $SherpaPath -ErrorAction SilentlyContinue; Err "sherpa-onnx archive download failed: $SherpaName" }
    } else {
        $NSlices = 8
        $Chunk = [math]::Ceiling([double]$Total / $NSlices)
        $Work = Join-Path ([System.IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString("N"))
        New-Item -ItemType Directory -Force -Path $Work | Out-Null
        $Jobs = @()
        for ($i = 0; $i -lt $NSlices; $i++) {
            $Start = [int64]$i * $Chunk
            $End = [int64]($i + 1) * $Chunk - 1
            if ($End -ge $Total) { $End = $Total - 1 }
            $Jobs += Start-Job -ScriptBlock {
                param($u, $s, $e, $out)
                for ($a = 1; $a -le 5; $a++) {
                    if (curl.exe -fsSL -r "$s-$e" -o $out $u) { return 0 }
                    Start-Sleep -Seconds ($a * 2)
                }
                return 1
            } -ArgumentList $SherpaUrl, $Start, $End, (Join-Path $Work "slice_$i")
        }
        $AllOk = $true
        foreach ($J in $Jobs) {
            $R = ($J | Wait-Job | Receive-Job)
            if ($R -ne 0) { $AllOk = $false }
        }
        Remove-Job $Jobs -Force -ErrorAction SilentlyContinue
        if (-not $AllOk) {
            Remove-Item $Work -Recurse -Force -ErrorAction SilentlyContinue
            Err "sherpa-onnx parallel download failed (a slice failed after 5 tries)"
        }
        $Stream = [System.IO.File]::Create($SherpaPath)
        for ($i = 0; $i -lt $NSlices; $i++) {
            $Slice = Join-Path $Work "slice_$i"
            $Bytes = [System.IO.File]::ReadAllBytes($Slice)
            $Stream.Write($Bytes, 0, $Bytes.Length)
        }
        $Stream.Close()
        $Got = (Get-Item $SherpaPath).Length
        Remove-Item $Work -Recurse -Force -ErrorAction SilentlyContinue
        if ($Got -ne $Total) {
            Remove-Item $SherpaPath -ErrorAction SilentlyContinue
            Err ("size mismatch: got " + $Got + ", want " + $Total)
        }
    }
    Ok ("{0}  ({1} MB)" -f $SherpaPath, [math]::Round((Get-Item $SherpaPath).Length / 1MB, 1))
}

# ── cargo build ────────────────────────────────────────────────────────────────
if ($Release) {
    Say "cargo build -p chatx --target $Target --release"
    cargo build -p chatx --target $Target --release
}
else {
    Say "cargo build -p chatx --target $Target (debug)"
    cargo build -p chatx --target $Target
}
if ($LASTEXITCODE -ne 0) { Err "cargo build failed (exit $LASTEXITCODE)" }

$Bin = Join-Path $Root "target\$Target\$Mode\chatx.exe"
if (-not (Test-Path $Bin)) { Err "binary not found: $Bin" }
Ok "built:  $Bin  ($([math]::Round((Get-Item $Bin).Length / 1MB,1)) MB)"

# ── X mini-app artifacts (x-t/) ─────────────────────────────────────────────────
# Built via scripts/build_x.ps1 (wasm32-wasip1); placed next to chatx.exe so the
# X extension page works after extraction.
$XBuild = Join-Path $Root "scripts\build_x.ps1"
if (Test-Path $XBuild) {
    Say "building X mini-app (x-t/)"
    & $XBuild
    if ($LASTEXITCODE -ne 0) { Write-Host "   (build_x.ps1 failed — X page will be unavailable)" -ForegroundColor Yellow }
} else {
    Write-Host "   (build_x.ps1 not found — relying on a prebuilt x-t/)" -ForegroundColor Yellow
}

# ── package ────────────────────────────────────────────────────────────────────
# Kill any running chatx.exe so we can overwrite the packaged copy.
Get-Process chatx -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 500

Say "packaging -> $OutDir"
New-Item -ItemType Directory -Force $OutDir | Out-Null

# Overwrite in place (avoids "directory in use" errors when the folder is open in Explorer).
Copy-Item $Bin (Join-Path $OutDir "chatx.exe") -Force

# Runtime DLLs — on Windows the voice backends link in shared posture:
# sherpa-onnx (TTS/speaker) + onnxruntime. (The STT ggml/vulkan libs are
# statically linked into the exe by llama-cpp-sys-2.)
# Their build scripts stage the DLLs next to the exe (the cargo profile dir);
# bundle them so the packaged app runs on machines without the toolchains.
# (The MSVC runtime is a system prerequisite — it comes from the VC++ redist,
#  not from this build. The ggml/vulkan STT+LLM libs are statically linked.)
$BinDir = Split-Path $Bin
# Exclude chatx.dll — that's the app's own cdylib artifact, not a runtime dep.
$RuntimeDlls = @(Get-ChildItem $BinDir -Filter *.dll -File -ErrorAction SilentlyContinue |
    Where-Object { $_.Name -ne "chatx.dll" })
if ($RuntimeDlls.Count -gt 0) {
    foreach ($dll in $RuntimeDlls) {
        Copy-Item $dll.FullName (Join-Path $OutDir $dll.Name) -Force
    }
    Ok "bundled $($RuntimeDlls.Count) runtime DLL(s): $(($RuntimeDlls | ForEach-Object { $_.Name }) -join ', ')"
} else {
    Write-Host "   (no runtime DLLs next to the exe — nothing to bundle)" -ForegroundColor Yellow
}

$XDir = Join-Path $Root "x-t"
if (Test-Path $XDir) {
    Remove-Item -Recurse -Force (Join-Path $OutDir "x-t") -ErrorAction SilentlyContinue
    Copy-Item -Recurse -Force $XDir (Join-Path $OutDir "x-t")
    Ok "bundled x-t/ into the package"
} else {
    Write-Host "   (x-t/x.hello artifact absent — X extension page will report missing wasm)" -ForegroundColor Yellow
}

$Zip = Join-Path $OutDir ("chatx-x64-{0}-windows.zip" -f $Mode)
$zipEntries = @( (Join-Path $OutDir "chatx.exe") )
foreach ($dll in $RuntimeDlls) { $zipEntries += (Join-Path $OutDir $dll.Name) }
if (Test-Path (Join-Path $OutDir "x-t")) { $zipEntries += (Join-Path $OutDir "x-t") }
Compress-Archive -Path $zipEntries -DestinationPath $Zip -Force
Ok "zip:  $Zip  ($([math]::Round((Get-Item $Zip).Length / 1KB,0)) KB)"

Write-Host ""
Write-Host "──── done ────"
Write-Host ""
Write-Host "OK.  Extract the zip, double-click  chatx.exe  to launch." -ForegroundColor Green
