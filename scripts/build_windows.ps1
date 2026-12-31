# build_windows.ps1 — Chatx Windows desktop build & packaging (native PowerShell).
#
# Runs on a Windows host under Windows PowerShell 5.1+ or PowerShell 7.
# Target: x86_64-pc-windows-msvc (auto-detects VS C++ Build Tools via vswhere)
#
# Produces TWO release packages (release mode), differing only in the compiled-in
# ggml GPU backend (the CX_GPU_BACKEND env var, consumed by the vendored
# llama-cpp-sys-2 build.rs — see scripts\build_windows.ps1 and vendor/.../
# build.rs):
#   build\windows\chatx-x64-release-cuda-windows.zip
#   build\windows\chatx-x64-release-vulkan-windows.zip
# Each contains chatx.exe + the runtime DLLs it imports (sherpa-onnx /
# onnxruntime). llama.cpp, sqlite3 and skia link statically into the exe;
# sherpa-onnx ships as shared DLLs on Windows because its static prebuilt uses
# the /MT CRT, which cannot mix with the /MD exe (see crates/voice/Cargo.toml).
#
#   cuda   backend — GGML_CUDA. The ONLY backend that sees TCC-mode Tesla cards
#                    (the data-center driver default). Needs nvcc on PATH.
#   vulkan backend — GGML_VULKAN (GGML_CUDA off). Needs the Vulkan SDK
#                    (VULKAN_SDK). The exe imports vulkan-1.dll and runs on
#                    WDDM-mode GPUs; on a TCC-only box Vulkan sees no device and
#                    the LLM falls back to CPU.
# Both backends honour the app's [gpu] config (crates/core/config.toml):
# device = "auto" (default) picks the single GPU with the most free memory;
# a device list + split_mode spreads the model across cards.
#
# Usage:
#   .\scripts\build_windows.ps1                    # Release (default): cuda + vulkan
#   .\scripts\build_windows.ps1 -Backend cuda       # only the CUDA variant
#   .\scripts\build_windows.ps1 -Backend vulkan     # only the Vulkan variant
#   .\scripts\build_windows.ps1 -Dev                # Debug build (fast iteration)
#   .\scripts\build_windows.ps1 -Clean              # wipe the target dir first
#
# Pre-reqs:
#   rust, rustup, and VS C++ Build Tools (auto-detected via vswhere)
#   Windows 10+ ships Compress-Archive, so no extra zip tool is needed.
#   Icon is embedded at compile time via winres (app-icon.ico).
#   CUDA toolkit (nvcc) on PATH — the cuda variant (and the default posture).
#   Vulkan SDK (VULKAN_SDK set) — only for the vulkan variant.

[CmdletBinding()]
param(
    [switch]$Release,
    [switch]$Dev,
    [switch]$Clean,
    [ValidateSet("both", "cuda", "vulkan")]
    [string]$Backend = "both",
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

# Windows PowerShell 5.1 turns a native command's stderr into ErrorRecords; under
# $ErrorActionPreference = "Stop" the very first progress line (cargo/rustup
# write to stderr) would terminate the script as a NativeCommandError. Native
# invocations therefore run through this helper with a temporarily relaxed
# preference; real failures are still caught by the $LASTEXITCODE checks at the
# call sites (same pattern as scripts/build_x.ps1).
function Invoke-Native { param([scriptblock]$Cmd) $p = $ErrorActionPreference; $ErrorActionPreference = "Continue"; try { & $Cmd } finally { $ErrorActionPreference = $p } }

Write-Host ""
Write-Host ("──── chatx Windows build  (target = {0}, {1}) ────" -f $Target, $Mode)

# ── toolchain sanity ───────────────────────────────────────────────────────────
function CmdOnPath($name) { return [bool](Get-Command -Name $name -ErrorAction SilentlyContinue) }

if (-not (CmdOnPath "cargo"))  { Err "cargo not found on PATH. Install Rust: https://rustup.rs" }
if (-not (CmdOnPath "rustup")) { Err "rustup not found on PATH. Install Rust: https://rustup.rs" }

# ── rustup target ──────────────────────────────────────────────────────────────
$installed = (Invoke-Native { rustup target list --installed }) -split "`n" | ForEach-Object { $_.Trim() }
if ($installed -notcontains $Target) {
    Say "rustup target add $Target"
    Invoke-Native { rustup target add $Target } | Out-Null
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

# ── Vulkan SDK linker path ─────────────────────────────────────────────────────
# The vulkan variant links vulkan-1.lib; the vendored build.rs already adds
# VULKAN_SDK\Lib via rustc-link-search when CX_GPU_BACKEND=vulkan, and putting
# it on LIB too is belt-and-suspenders (harmless no-op for the cuda variant).
if ($env:VULKAN_SDK) {
    $VkLib = Join-Path $env:VULKAN_SDK "Lib"
    if ((Test-Path $VkLib) -and (@($env:LIB -split ';') -notcontains $VkLib)) {
        $env:LIB = if ($env:LIB) { "$env:LIB;$VkLib" } else { $VkLib }
        Say "LIB += $VkLib (Vulkan SDK)"
    }
}

# ── static CRT (/MT) everywhere — opt-in via CX_STATIC_CRT=1 ─────────────────
# An all-static-CRT build would yield ONE executable with no DLLs and no VC++
# redist dependency — but it requires a /MT skia, and rust-skia publishes no
# static-CRT Windows prebuilt (source-build fallback needs googlesource). The
# default Windows build therefore stays /MD and ships the sherpa DLLs. Set
# CX_STATIC_CRT=1 to force the static CRT across the board:
#   _CL_ = /MT            — cl.exe appends it to EVERY compile (cc-rs-built C:
#                           libsqlite3-sys's bundled sqlite3.c, ring, …)
#   +crt-static (RUSTFLAGS) — Rust std links the static CRT to match
#   LLAMA_STATIC_CRT = 1  — the vendored llama-cpp-sys-2 passes /MT to its
#                           CMake build as well
if ($env:CX_STATIC_CRT -eq "1") {
    $env:_CL_ = "/MT"
    $Tu = ($Target -replace '[^A-Za-z0-9]', '_').ToUpper()
    $RustflagsVar = "CARGO_TARGET_${Tu}_RUSTFLAGS"
    $Cur = [Environment]::GetEnvironmentVariable($RustflagsVar)
    if (-not $Cur) { $Cur = "" }
    if ($Cur -notmatch "crt-static") {
        Set-Item -Path "env:$RustflagsVar" -Value $(if ($Cur) { "$Cur -C target-feature=+crt-static" } else { "-C target-feature=+crt-static" })
    }
    $env:LLAMA_STATIC_CRT = "1"
    Say "static CRT: _CL_=/MT, $RustflagsVar=+crt-static, LLAMA_STATIC_CRT=1"
}

# ── CMake generator: Ninja ────────────────────────────────────────────────────
# The vendored llama-cpp-sys-2 builds llama.cpp through cmake-rs, which defaults
# to the Visual Studio generator on Windows. Its MSBuild custom-build steps run
# through generated cmd batch scripts, and under heavy parallelism that batch
# machinery breaks with "系统找不到指定的批处理标签 - VCEnd" / MSB8066 cascades
# (observed at the default all-cores parallelism). Ninja (shipped with VS, found
# on PATH via vcvars) builds the same sources without the batch layer. Override
# by setting CMAKE_GENERATOR in the environment before running this script.
if (-not $env:CMAKE_GENERATOR) {
    $env:CMAKE_GENERATOR = "Ninja"
    Say "CMAKE_GENERATOR = Ninja (MSBuild batch layer avoids VCEnd failures)"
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
# Windows voice builds link sherpa-onnx in *shared* posture (crates/voice/
# Cargo.toml: the static prebuilt uses the /MT CRT and clashes with the /MD
# exe), so the shared archive is the one that must be present.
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

# ── GPU-backend variants to produce ─────────────────────────────────────────────
# "cuda"   — GGML_CUDA compiled in; the ONLY backend that sees TCC-mode Tesla
#            cards. Needs the CUDA toolkit (nvcc) — a pre-req of this script.
# "vulkan" — GGML_VULKAN compiled in, GGML_CUDA off; needs the Vulkan SDK
#            (VULKAN_SDK). The exe imports vulkan-1.dll and runs on WDDM-mode
#            GPUs; on a TCC-only box Vulkan sees no device (LLM falls back to
#            CPU), so this is the build for WDDM-mode deployments.
# Both exes honour the app's [gpu] config the same way: device = "auto"
# (default) → the single GPU with the most free memory; a device list +
# split_mode spreads the model across cards (crates/core/config.toml).
$Variants = if ($Backend -eq "both") { @("cuda", "vulkan") } else { @($Backend.ToLowerInvariant()) }

Write-Host ""
Write-Host ("──── chatx Windows build  (target = {0}, {1}, variants = {2}) ────" -f $Target, $Mode, ($Variants -join "+"))

# ── helper: Vulkan SDK sanity (vulkan variant only) ───────────────────────────
function Assert-VulkanSdk {
    $sdk = $env:VULKAN_SDK
    if (-not $sdk -or -not (Test-Path $sdk)) {
        Err @"
The Vulkan variant requires the Vulkan SDK (VULKAN_SDK env var not set).
Install it from https://vulkan.lunarg.com/sdk/home — the installer sets
VULKAN_SDK automatically. (Or build only the CUDA variant: -Backend cuda)
"@
    }
    if (-not (Test-Path (Join-Path $sdk "Lib\vulkan-1.lib"))) {
        Err "VULKAN_SDK is set ($sdk) but Lib\vulkan-1.lib is missing — broken SDK installation?"
    }
    Ok "Vulkan SDK: $sdk"
}

# ── helper: transitive closure of non-system DLL imports of an exe ─────────────
function Get-ShipableImports([string]$file, [string]$binDir) {
    foreach ($l in (& dumpbin /dependents $file 2>$null)) {
        if ($l -match '^\s*([A-Za-z0-9_\-\.]+\.dll)\s*$') {
            $n = $Matches[1]
            # Ship it when the build staged it next to the exe (the sherpa
            # archive's DLLs). Real Windows system DLLs (kernel32, …) are
            # imported too but never staged there — and a third-party DLL
            # that merely happens to live in System32 on THIS machine
            # (onnxruntime.dll, installed by other software) must still
            # ship, so presence in System32 is NOT the filter.
            if ((Test-Path (Join-Path $binDir $n)) -and ($n -ne "chatx.dll")) { $n }
        }
    }
}

# ── helper: verify the exe actually imports the intended GPU backend ───────────
# Guards against a stale CMake cache leaking the other backend into the exe
# (the cuda exe must import cudart64_*.dll; the vulkan exe must import
# vulkan-1.dll and NOTHING cuda).
function Test-VariantImports([string]$exe, [string]$variant) {
    if (-not (CmdOnPath "dumpbin")) {
        Write-Host "   (dumpbin unavailable — skipping the import-table check)" -ForegroundColor Yellow
        return
    }
    $dlls = @()
    foreach ($l in (& dumpbin /dependents $exe 2>$null)) {
        if ($l -match '^\s*([A-Za-z0-9_\-\.]+\.dll)\s*$') { $dlls += $Matches[1] }
    }
    $hasCudart = @($dlls | Where-Object { $_ -match '^cudart' }).Count -gt 0
    $hasVulkan = $dlls -contains "vulkan-1.dll"
    if ($variant -eq "vulkan") {
        if (-not $hasVulkan) { Err "the vulkan-variant exe does not import vulkan-1.dll — stale CMake cache? Re-run with -Clean." }
        if ($hasCudart) { Err "the vulkan-variant exe imports cudart* — CUDA leaked into the Vulkan build. Re-run with -Clean." }
        Ok "import table: vulkan-1.dll (Vulkan backend confirmed)"
    }
    else {
        if (-not $hasCudart) { Err "the cuda-variant exe does not import cudart* — stale CMake cache? Re-run with -Clean." }
        Ok "import table: cudart* (CUDA backend confirmed)"
    }
}

# ── X mini-app artifacts (x-t/) ─────────────────────────────────────────────────
# Built via scripts/build_x.ps1 (wasm32-wasip1); backend-independent — built
# once, shared by every variant package.
$XBuild = Join-Path $Root "scripts\build_x.ps1"
if (Test-Path $XBuild) {
    Say "building X mini-app (x-t/)"
    & $XBuild
    if ($LASTEXITCODE -ne 0) { Write-Host "   (build_x.ps1 failed — X page will be unavailable)" -ForegroundColor Yellow }
} else {
    Write-Host "   (build_x.ps1 not found — relying on a prebuilt x-t/)" -ForegroundColor Yellow
}

# Kill any running chatx.exe so we can overwrite the packaged copy.
Get-Process chatx -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 500

Say "output dir -> $OutDir"
# Start from an empty output dir: stale artifacts from earlier build postures
# (DLLs an older script bundled, old zips) must not linger next to the new ones.
if (Test-Path $OutDir) { Remove-Item -Recurse -Force $OutDir }
New-Item -ItemType Directory -Force $OutDir | Out-Null

# ── build + package, one pass per GPU-backend variant ──────────────────────────
# CX_GPU_BACKEND (consumed by the vendored llama-cpp-sys-2 build.rs) flips the
# compiled-in ggml backend between the cargo passes; the CMake cache flips with
# it (the build.rs forces a reconfigure while the override is set).
foreach ($Variant in $Variants) {
    Write-Host ""
    Write-Host ("──── chatx {0} variant  ({1}) ────" -f $Variant, $Mode)

    if ($Variant -eq "vulkan") { Assert-VulkanSdk }

    $env:CX_GPU_BACKEND = $Variant
    Say "CX_GPU_BACKEND=$Variant"
    if ($Release) {
        Say "cargo build -p chatx --target $Target --release"
        Invoke-Native { cargo build -p chatx --target $Target --release }
    }
    else {
        Say "cargo build -p chatx --target $Target (debug)"
        Invoke-Native { cargo build -p chatx --target $Target }
    }
    if ($LASTEXITCODE -ne 0) { Err "cargo build failed (exit $LASTEXITCODE) for the $Variant variant" }

    $Bin = Join-Path $Root "target\$Target\$Mode\chatx.exe"
    if (-not (Test-Path $Bin)) { Err "binary not found: $Bin" }
    Ok "built:  $Bin  ($([math]::Round((Get-Item $Bin).Length / 1MB,1)) MB)"

    Test-VariantImports $Bin $Variant

    # ── stage this variant's package contents ──
    $Stage = Join-Path $OutDir ("stage-{0}" -f $Variant)
    if (Test-Path $Stage) { Remove-Item -Recurse -Force $Stage }
    New-Item -ItemType Directory -Force $Stage | Out-Null

    # Overwrite in place (avoids "directory in use" errors when the folder is open in Explorer).
    Copy-Item $Bin (Join-Path $Stage "chatx.exe") -Force

    # Runtime DLLs — on Windows the voice backends link in shared posture:
    # sherpa-onnx (TTS/speaker) + onnxruntime. (The ggml/vulkan STT+LLM libs are
    # statically linked into the exe by llama-cpp-sys-2.) Bundle the TRANSITIVE
    # closure of non-system DLL imports: the exe imports sherpa-onnx-c-api.dll,
    # which itself imports onnxruntime.dll — checking only the exe's imports would
    # miss it. Stale DLLs from earlier build postures lingering in the cargo
    # profile dir are ignored (nothing imports them). (chatx.dll is the app's own
    # cdylib artifact, not a runtime dep.)
    $BinDir = Split-Path $Bin
    $ShipDlls = @()
    if (CmdOnPath "dumpbin") {
        $seen = @{}
        $queue = New-Object System.Collections.Queue
        foreach ($n in (Get-ShipableImports (Join-Path $BinDir "chatx.exe") $BinDir | Select-Object -Unique)) {
            if (-not $seen.ContainsKey($n)) { $seen[$n] = $true; $queue.Enqueue($n); $ShipDlls += $n }
        }
        while ($queue.Count -gt 0) {
            $cur = $queue.Dequeue()
            foreach ($n in (Get-ShipableImports (Join-Path $BinDir $cur) $BinDir | Select-Object -Unique)) {
                if (-not $seen.ContainsKey($n)) { $seen[$n] = $true; $queue.Enqueue($n); $ShipDlls += $n }
            }
        }
    } else {
        # No dumpbin — fall back to shipping every non-chatx DLL next to the exe.
        $ShipDlls = @(Get-ChildItem $BinDir -Filter *.dll -File -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -ne "chatx.dll" } | ForEach-Object { $_.Name })
    }
    foreach ($n in $ShipDlls) {
        Copy-Item (Join-Path $BinDir $n) (Join-Path $Stage $n) -Force
    }
    if ($ShipDlls.Count -gt 0) {
        Ok "bundled $($ShipDlls.Count) runtime DLL(s): $($ShipDlls -join ', ')"
    } else {
        Write-Host "   (no runtime DLLs needed next to the exe)" -ForegroundColor Yellow
    }

    $XDir = Join-Path $Root "x-t"
    if (Test-Path $XDir) {
        Copy-Item -Recurse -Force $XDir (Join-Path $Stage "x-t")
        Ok "bundled x-t/ into the package"
    } else {
        Write-Host "   (x-t/x.canvas-demo artifact absent — X extension page will report missing wasm)" -ForegroundColor Yellow
    }

    $Zip = Join-Path $OutDir ("chatx-x64-{0}-{1}-windows.zip" -f $Mode, $Variant)
    $zipEntries = @( (Join-Path $Stage "chatx.exe") )
    foreach ($n in $ShipDlls) { $zipEntries += (Join-Path $Stage $n) }
    if (Test-Path (Join-Path $Stage "x-t")) { $zipEntries += (Join-Path $Stage "x-t") }
    Compress-Archive -Path $zipEntries -DestinationPath $Zip -Force
    Ok "zip:  $Zip  ($([math]::Round((Get-Item $Zip).Length / 1KB,0)) KB)"
}

Write-Host ""
Write-Host "──── done ────"
Write-Host ""
Write-Host ("OK.  {0} package(s) in {1}: {2}" -f $Variants.Count, $OutDir, (($Variants | ForEach-Object { "chatx-x64-$Mode-$_-windows.zip" }) -join ", ")) -ForegroundColor Green
Write-Host "Extract a zip, double-click  chatx.exe  to launch." -ForegroundColor Green
