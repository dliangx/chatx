#!/usr/bin/env bash
# Chatx — Linux desktop build & packaging.
#
# Native to Linux: it builds against the host toolchain + system GUI libraries
# (slint → wayland/X11 → fontconfig, xkbcommon, gbm, drm, libseat, pipewire,
# alsa, zbus). There is no macOS/Windows cross path here — cross-compiling a
# full GUI stack needs a complete per-target Linux sysroot + pkg-config and a
# dozen shared libs at runtime, which is fragile and not worth maintaining.
#
#   Linux host (native, any arch)      →  ./scripts/build_linux.sh
#   x86_64 Linux CI building an ARM64  →  CX_ARCH=aarch64 ./scripts/build_linux.sh
#                                         (host must have the cross gcc + sysroot)
#   macOS / Windows                    →  build inside a Linux container/VM, e.g.:
#       docker run --rm -it -v "$PWD":/w -w /w \
#         rust:1-x86_64 bash -lc "apt-get update && apt-get install -y \
#         pkg-config libxcb1-dev libx11-dev libxrandr-dev libxkbcommon-dev \
#         libwayland-dev libpixman-1-dev libfontconfig1-dev libegl-dev \
#         libgbm-dev libasound2-dev libpipewire-0.3-dev \
#         libvulkan-dev glslc spirv-headers \
#         && cargo build -p chatx --release && cp target/release/chatx ."
#
# Produces, in `build/linux/`, one binary per GPU generation (each with a
# fatbin for ONE architecture family — small and targeted):
#   chatx_volta  chatx_ampere  chatx_ada  chatx_hopper  chatx_blackwell
# plus the transcribe-cpp shared runtime family (libtranscribe/libggml*.so*,
# arch-independent — one copy serves every variant), x-t/, chatx.desktop and
# chatx.png. Build a subset with e.g. `CX_VARIANTS="ampere ada" ./scripts/build_linux.sh`.
#
# Usage:
#   ./scripts/build_linux.sh                 # Release, host-arch target, all variants
#   ./scripts/build_linux.sh --debug         # Debug build
#   ./scripts/build_linux.sh --clean         # Wipe cargo artifacts for target first
#   CX_ARCH=aarch64 ./scripts/build_linux.sh # Cross arch on a Linux that has the toolchain
#   CX_VARIANTS="ampere" ./scripts/build_linux.sh   # one variant only
#
# Set CC / CXX / AR in the environment to force a specific compiler.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

RELEASE="release"
CLEAN=0
OUT_DIR="$ROOT/build/linux"

while [ $# -gt 0 ]; do
  case "$1" in
    --release)  RELEASE="release" ;;
    --debug)    RELEASE="" ;;
    --clean)    CLEAN=1 ;;
    -h|--help)  grep '^#' "$0" | sed 's/^# \?//'; exit 0 ;;
    *)          echo "unknown flag: $1" >&2; exit 2 ;;
  esac
  shift
done

MODE="${RELEASE:-debug}"
LIBC="${LIBC:-gnu}"   # override with LIBC=musl for a static build (needs musl dev pkgs)
# Map `uname -m` (arm64/x86_64/aarch64) to a Rust target arch.
HOST_ARCH="$(uname -m)"
case "$HOST_ARCH" in
  x86_64|amd64)   RUST_ARCH="x86_64"   ;;
  arm64|aarch64)  RUST_ARCH="aarch64"  ;;
  *)              RUST_ARCH="$HOST_ARCH" ;;
esac
# Cross-arch on a Linux host that has the matching cross toolchain + sysroot
# (e.g. an x86_64 CI producing an aarch64 build for an ARM server).
if [ -n "${CX_ARCH:-}" ]; then RUST_ARCH="$CX_ARCH"; fi
TARGET="${RUST_ARCH}-unknown-linux-${LIBC}"

ON_LINUX=false
[ "$(uname -s)" = "Linux" ] && ON_LINUX=true

if ! $ON_LINUX; then
  cat >&2 <<EOF
✗ build_linux.sh must run on a Linux host (it links against system GUI libs).

You are on $(uname -s). Options:
  1. Run this script on a Linux machine / VM (preferred).
  2. Build inside a Linux container with the GUI dev packages installed —
     see the Docker one-liner in this script's header.

There is no macOS/Windows cross path: a full slint GUI app needs a complete
per-target sysroot + pkg-config + ~a dozen shared libs, so we only build natively.
EOF
  exit 1
fi

# ── toolchain ───────────────────────────────────────────────────────────────
# Native / Linux cross-arch: use the host gcc (or a CC in the environment).
if [ -z "${CC:-}" ]; then
  # A same-arch or cross gcc on PATH (e.g. aarch64-linux-gnu-gcc) wins, else cc.
  for c in "${RUST_ARCH}-linux-gnu-gcc" "cc" "gcc"; do
    if command -v "$c" >/dev/null; then CC="$c"; break; fi
  done
fi
CXX=""
case "${CC}" in
  *-gcc) CXX="${CC%-gcc}-g++" ;;
  gcc)    CXX="g++" ;;
  cc)     CXX="g++" ;;
esac
AR=""
case "${CC}" in
  *-gcc) AR="${CC%-gcc}-ar" ;;
  gcc)  AR="ar" ;;
  cc)   AR="gcc-ar" ;;
esac
[ -n "$CC" ]  && export CC
[ -n "$CXX" ] && export CXX
[ -n "$AR" ]  && export AR

# rustc needs the (cross-)gcc as its linker when building a different arch;
# for a same-arch native build the default linker already works, but pinning it
# to the chosen CC is harmless and makes cross-arch on Linux deterministic.
if [ -n "${CX_ARCH:-}" ]; then
  TU="$(printf '%s' "$TARGET" | tr '[:lower:]' '[:upper:]' | tr '-' '_')"
  export "CARGO_TARGET_${TU}_LINKER=$(basename "$CC")"
fi

echo "──────── chatx Linux build ────────"
echo "  host   : $(uname -s)/$(uname -m) (Linux native)"
echo "  target : $TARGET"
echo "  mode   : $MODE"
echo "  cc     : ${CC:-unset}${CXX:+   cxx: $CXX}${AR:+   ar: $AR}"

# ── CUDA static-runtime search path (llama.cpp LLM backend) ─────────────────
# crates/agent enables llama-cpp-2's `cuda` feature on Linux; llama-cpp-sys-2
# links the *static* CUDA runtime there (cudart_static, cublas_static,
# cublasLt_static, culibos) and finds library dirs via find_cuda_helper, which
# only probes $ROOT/lib64-style layouts (/usr/local/cuda, /opt/cuda, …).
# Debian/Ubuntu's nvidia-cuda-dev instead puts everything in the multiarch dir
# (/usr/lib/x86_64-linux-gnu) — the helper finds nothing, rustc gets no -L flag
# and fails with "could not find native static library `cudart_static`".
# Feed rustc the dir that actually holds the static runtime, when present.
TU="$(printf '%s' "$TARGET" | tr '[:lower:]' '[:upper:]' | tr '-' '_')"
cuda_rf=""
for d in "/usr/lib/$(gcc -dumpmachine 2>/dev/null)" /usr/lib64 /usr/local/cuda/lib64 /opt/cuda/lib64; do
  if [ -f "$d/libcudart_static.a" ]; then
    cuda_rf="-L native=$d"
    echo "  cuda : static runtime in $d (added to target rustflags)"
    break
  fi
done
# The final binary also needs an $ORIGIN runpath: transcribe-cpp builds in
# *shared* posture on Linux (the duplicate-ggml fix — see crates/voice/Cargo.toml:
# llama-cpp-sys-2 and transcribe-cpp-sys each vendor a different ggml revision
# whose enum values have diverged, so they cannot be merged into one static
# binary) and the packaging step bundles its runtime .so files next to the
# binaries. Target-specific (not the global RUSTFLAGS) so host/wasm builds stay
# untouched.
export "CARGO_TARGET_${TU}_RUSTFLAGS=${RUSTFLAGS:-} ${cuda_rf} -C link-arg=-Wl,-rpath,\$ORIGIN"

# CUDA host code must be position-independent: the final binary is a PIE (and
# the cdylib is a shared object), and nvcc does NOT pass -fPIC to its host
# compiler by default — the ggml-cuda objects then carry R_X86_64_PC32
# relocations against libc symbols and the link fails ("relocation
# R_X86_64_PC32 cannot be used against symbol 'stderr'; recompile with -fPIC").
# NVCC_PREPEND_FLAGS is read by nvcc itself on every invocation — unlike cargo
# env/fingerprint plumbing, this reaches the compiler directly.
export NVCC_PREPEND_FLAGS="${NVCC_PREPEND_FLAGS:-} -Xcompiler=-fPIC"
export CMAKE_POSITION_INDEPENDENT_CODE=ON
export CMAKE_CUDA_FLAGS="${CMAKE_CUDA_FLAGS:+$CMAKE_CUDA_FLAGS }-Xcompiler=-fPIC"
# llama-cpp-sys-2 declares rerun-if-env-changed=CUDA_PATH; exporting it gives
# cargo one more reason to re-run the build script when the posture above
# changes (it is otherwise inert for toolkit lookup, which goes through nvcc).
export CUDA_PATH="${CUDA_PATH:-/usr}"

# ── optional dynamic CUDA runtime (CX_DYNAMIC_CUDA=1) ───────────────────────
# llama-cpp-sys-2's build.rs hard-codes static CUDA linking on Linux:
#   static=cudart_static + cublas_static + cublasLt_static + culibos
# NVIDIA's static archives embed device code for ALL architectures, and ONE
# cublas_static dispatch member references cublasLt symbols — so the linker
# cascades and pulls in the ENTIRE cublasLt archive (~282k symbols) even
# though llama.cpp never calls cublasLt. That is the ~437 MiB .nv_fatbin every
# binary carries.
#
# CX_DYNAMIC_CUDA=1 patches the vendored build.rs in the cargo registry to link
# the runtime dynamically instead (dylib=cudart, dylib=cublas; the cublasLt and
# culibos static lines are dropped — cublasLt is only ever pulled in by the
# static-archive cascade, and dynamic cublas resolves it via its own DT_NEEDED).
# Each binary then keeps only app code + ggml-cuda's own single-arch fatbin, and
# the packaging step bundles libcublas.so.12 / libcublasLt.so.12 /
# libcudart.so.12 next to the binaries (RUNPATH=$ORIGIN finds them). Boxes that
# already ship the CUDA runtime (GPU servers with the toolkit installed) can
# delete the bundled copies — the binary itself no longer carries the fatbin.
#
# CX_DYNAMIC_CUDA=0 (default) restores the pristine build.rs. The patch is
# idempotent and self-healing: if the cargo registry is ever re-extracted, the
# next build re-applies it.
CX_DYNAMIC_CUDA="${CX_DYNAMIC_CUDA:-0}"
patch_llama_build_rs() {
  local lockver rs found=0
  # tr -d '\r': the Windows checkout has CRLF Cargo.lock — a stray CR would
  # end up in lockver and silently break the glob below.
  lockver=$( { grep -A1 '^name = "llama-cpp-sys-2"' "$ROOT/Cargo.lock" 2>/dev/null || true; } \
    | grep '^version' | head -1 | sed -E 's/.*"(.*)"/\1/' | tr -d '\r')
  [ -n "$lockver" ] || { echo "  ?? llama-cpp-sys-2 not in Cargo.lock — cannot patch" >&2; return 0; }
  for rs in "$HOME/.cargo/registry/src/"*/llama-cpp-sys-2-"$lockver"/build.rs; do
    [ -f "$rs" ] || continue
    found=1
    if [ "$CX_DYNAMIC_CUDA" = "1" ]; then
      [ -f "$rs.cx-bak" ] || cp -p "$rs" "$rs.cx-bak"
      sed -i \
        -e 's/rustc-link-lib=static=cudart_static/rustc-link-lib=dylib=cudart/' \
        -e 's/rustc-link-lib=static=cublas_static/rustc-link-lib=dylib=cublas/' \
        -e '/rustc-link-lib=static=cublasLt_static/d' \
        -e '/rustc-link-lib=static=culibos/d' \
        "$rs"
    elif [ -f "$rs.cx-bak" ]; then
      cp -p "$rs.cx-bak" "$rs"
    fi
  done
  if [ "$found" = 1 ]; then
    echo "  cuda : llama-cpp-sys-2-$lockver build.rs -> $( [ "$CX_DYNAMIC_CUDA" = 1 ] && echo 'DYNAMIC cudart/cublas (no cublasLt)' || echo 'static (pristine)' )"
  elif [ "$CX_DYNAMIC_CUDA" = "1" ]; then
    echo "  ?? CX_DYNAMIC_CUDA=1 but no llama-cpp-sys-2-$lockver source in the registry — build stays static" >&2
  fi
}
patch_llama_build_rs

# ── per-architecture variants (CUDA fatbin) ─────────────────────────────────
# The user-facing deliverables are one binary per GPU generation:
#   chatx_volta / chatx_ampere / chatx_ada / chatx_hopper / chatx_blackwell
# Each carries a fatbin for ONE architecture family only (smaller binaries).
# CMAKE_CUDA_ARCHITECTURES is the cmake knob; ggml-cuda's CMakeLists only
# picks its own arch list when the variable is UNDEFINED, so setting it wins.
# llama-cpp-sys-2 forwards CMAKE_* env vars into its CMake cache — but cargo
# may replay a cached build-script run and never re-invoke cmake, so when the
# arch set changes we wipe that package's build dir (the proven way to force a
# fresh build-script run + cmake reconfigure + .cu recompile).
CX_VARIANTS="${CX_VARIANTS:-volta ampere ada hopper blackwell}"
variant_archs() {
  case "$1" in
    volta)     echo "70"   ;;  # V100 / Titan V
    ampere)   echo "86"   ;;  # RTX 30xx (A100 is sm_80 — add via CX_ARCH_AMPERE)
    ada)       echo "89"   ;;  # RTX 40xx / L40
    hopper)    echo "90"   ;;  # H100 / H200
    blackwell) echo "120a" ;;  # RTX 50xx (needs CUDA >= 12.8)
    *) return 1 ;;
  esac
}
# Per-family overrides: CX_ARCH_AMPERE="80;86" etc.
_arch_override() {
  local v; v="$(printf '%s' "$1" | tr '[:lower:]' '[:upper:]')"
  case "$v" in *[!A-Z0-9_]*) return 1 ;; esac
  eval "printf '%s' \"\${CX_ARCH_$v:-}\""
}

# ── GUI build deps (informational — required to compile) ───────────────────
# If the host lacks these the build will fail; print a pointer to install them.
if ! pkg-config --exists fontconfig 2>/dev/null; then
  cat >&2 <<'EOF'

⚠ fontconfig not found via pkg-config. The desktop build needs the dev packages
  (Debian/Ubuntu):
    apt install pkg-config libxcb1-dev libx11-dev libxrandr-dev libxkbcommon-dev \
                libwayland-dev libpixman-1-dev libfontconfig1-dev libegl-dev \
                libgbm-dev libasound2-dev libpipewire-0.3-dev
(Fedora: dnf install pkgconf pcre2-devel xcb-devel libX11-devel libXrandr-devel
         libxkbcommon-devel wayland-devel pixman-devel fontconfig-devel
         mesa-libEGL-devel mesa-libgbm-devel alsa-lib-devel pipewire-devel)
Continuing — the build will surface a hard error if any are missing.
EOF
fi

# ── Vulkan toolchain (STT backend) ──────────────────────────────────────────
# crates/voice enables transcribe-cpp's `vulkan` feature on Linux, and
# ggml-vulkan's CMake hard-requires find_package(Vulkan COMPONENTS glslc
# REQUIRED) + find_package(SPIRV-Headers CONFIG REQUIRED) — configure aborts
# without them (no CPU fallback). The Windows build gets this from the Vulkan
# SDK (build_windows.ps1 wires VULKAN_SDK's Lib dir into LIB); on Linux it
# comes from distro packages or the SDK.
if ! command -v glslc >/dev/null 2>&1 && [ -z "${VULKAN_SDK:-}" ]; then
  cat >&2 <<'EOF'

⚠ glslc not found and VULKAN_SDK is unset. The Linux STT backend (ggml-vulkan)
  needs a Vulkan toolchain at configure time:
    Debian/Ubuntu:
      apt install libvulkan-dev glslc spirv-headers
      (Ubuntu 22.04 may lack `glslc` — use the LunarG Vulkan SDK there)
    Fedora:
      dnf install vulkan-loader-devel vulkan-headers glslc spirv-headers-devel
    Arch:
      pacman -S vulkan-headers vulkan-icd-loader shaderc spirv-headers
    Any distro: the LunarG Vulkan SDK (sets VULKAN_SDK; ships glslc + SPIRV-Headers)
Continuing — CMake will fail hard if these are missing.
EOF
fi

# ── rustup target ───────────────────────────────────────────────────────────
# Non-interactive shells (cron, `wsl -e bash script.sh`, CI runners) don't load
# ~/.profile, so ~/.cargo/bin can be missing from PATH even though Rust is
# installed. Source the standard rustup env file if present.
if ! command -v cargo >/dev/null 2>&1 && [ -f "$HOME/.cargo/env" ]; then
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi
command -v cargo >/dev/null || { echo "missing tool: cargo" >&2; exit 1; }
if ! rustup target list --installed 2>/dev/null | grep -qx "$TARGET"; then
  echo "==> rustup target add $TARGET"
  rustup target add "$TARGET"
fi

# ── clean (optional) ────────────────────────────────────────────────────────
if [ "$CLEAN" -eq 1 ]; then
  echo "==> wiping $ROOT/target/$TARGET"
  rm -rf "$ROOT/target/$TARGET"
fi

# ── prefetch sherpa-onnx (voice STT/TTS) for this target ────────────────────
# chatx-voice links sherpa-onnx-sys, whose build.rs needs the matching static
# lib in SHERPA_ONNX_ARCHIVE_DIR; it aborts the build if it's missing.
#
# .cargo/config.toml pins SHERPA_ONNX_ARCHIVE_DIR to a macOS path
# (/Users/liang/Downloads) — that directory can't be created on a Linux host,
# so override it here. An exported value also wins over the config file when
# cargo runs the build scripts (cargo's [env] entries don't clobber an
# already-set environment variable), so the prefetch and the build agree on
# one directory.
export SHERPA_ONNX_ARCHIVE_DIR="${SHERPA_ONNX_ARCHIVE_DIR:-$HOME/Downloads}"
LINUX_ARCH="${TARGET%%-*}"
. "$ROOT/scripts/lib/sherpa_prefetch.sh"
sherpa_prefetch linux "$LINUX_ARCH" || exit 1

STAMP="$ROOT/target/.cx-cuda-arch"
STAGE="$ROOT/target/.cx-variants"
rm -rf "$STAGE"; mkdir -p "$STAGE"
built_variants=()
for v in $CX_VARIANTS; do
  case "$v" in *[!a-z0-9]*) echo "unknown variant: $v" >&2; exit 2 ;; esac
  archs="$(_arch_override "$v")"
  [ -n "$archs" ] || archs="$(variant_archs "$v")" || { echo "unknown variant: $v" >&2; exit 2; }
  # sm_120a needs nvcc >= 12.8 — skip with instructions rather than fail late.
  if [ "$v" = "blackwell" ]; then
    nvcc_ver=$( { nvcc --version 2>/dev/null || true; } | sed -nE 's/.*release ([0-9]+)\.([0-9]+).*/\1 \2/p' | head -1)
    nvcc_major=${nvcc_ver%% *}; nvcc_minor=${nvcc_ver##* }
    if [ -z "$nvcc_major" ] || [ "$nvcc_major" -lt 12 ] || { [ "$nvcc_major" -eq 12 ] && [ "${nvcc_minor:-0}" -lt 8 ]; }; then
      echo "  !! chatx_blackwell skipped: sm_120a needs a CUDA >= 12.8 toolkit (found ${nvcc_ver:-none})" >&2
      echo "     Upgrade (WSL): https://developer.nvidia.com/cuda-downloads (cuda-toolkit-12-8), then re-run." >&2
      continue
    fi
  fi
  echo "==> variant $v (CMAKE_CUDA_ARCHITECTURES=$archs)"
  export CMAKE_CUDA_ARCHITECTURES="$archs"
  # Arch set changed since the last build? Force a fresh llama-cpp-sys-2 run.
  if [ "$(cat "$STAMP" 2>/dev/null)" != "$archs" ]; then
    echo "$archs" > "$STAMP"
    rm -rf "$ROOT/target/$TARGET/$MODE/build/llama-cpp-sys-2"* 2>/dev/null || true
  fi

  if [ -n "$RELEASE" ]; then
    echo "==> cargo build -p chatx --target $TARGET --release"
    cargo build -p chatx --target "$TARGET" --release
  else
    echo "==> cargo build -p chatx --target $TARGET (debug)"
    cargo build -p chatx --target "$TARGET"
  fi
  BIN="$ROOT/target/$TARGET/$MODE/chatx"
  [ -x "$BIN" ] || { echo "binary not found: $BIN" >&2; exit 1; }
  # Stage the variant binary: the target dir is shared, so each arch switch
  # overwrites it — keep every variant's binary here for packaging.
  install -m 0755 "$BIN" "$STAGE/chatx_$v"
  built_variants+=("$v")
done
[ "${#built_variants[@]}" -gt 0 ] || { echo "no variants built" >&2; exit 1; }

# ── X mini-app artifacts (x-t/) — same self-contained approach as build_osx ──
# Built via scripts/build_x.sh (wasm32-wasip1); bundled next to the exe so the
# X extension page works after extraction. Warn + continue if unavailable.
if [ -x "$ROOT/scripts/build_x.sh" ]; then
  echo "==> building X mini-app (x-t/)"
  chmod +x "$ROOT/scripts/build_x.sh" 2>/dev/null || true
  bash "$ROOT/scripts/build_x.sh" || echo "   (build_x.sh failed — X page will be unavailable)"
fi

# ── package ─────────────────────────────────────────────────────────────────
echo "==> packaging $OUT_DIR"
rm -rf "$OUT_DIR"; mkdir -p "$OUT_DIR"
# One binary per requested variant (each: its own CUDA fatbin).
for v in "${built_variants[@]}"; do
  install -m 0755 "$STAGE/chatx_$v" "$OUT_DIR/chatx_$v"
done
# Release binaries carry ~79 MiB of symbol tables each; stripping is standard
# for shippable artifacts. CX_STRIP=0 keeps the symbols (debugging/backtraces).
if [ -n "$RELEASE" ] && [ "${CX_STRIP:-1}" != "0" ] && command -v strip >/dev/null 2>&1; then
  for v in "${built_variants[@]}"; do
    strip "$OUT_DIR/chatx_$v" 2>/dev/null || true
  done
  echo "    -> stripped ${#built_variants[@]} variant binaries (CX_STRIP=0 keeps symbols)"
fi

HAVE_X=0
if [ -f "$ROOT/x-t/x.hello/0.1.0/app.wasm" ]; then
  cp -R "$ROOT/x-t" "$OUT_DIR/x-t"
  HAVE_X=1
  echo "    -> bundled x-t/ ($(du -sh "$OUT_DIR/x-t" | awk '{print $1}'))"
else
  echo "   (x-t/x.hello artifact absent — X extension page will report missing wasm)"
fi

# ── transcribe-cpp shared runtime libraries ─────────────────────────────────
# On Linux, transcribe-cpp builds in *shared* posture (the duplicate-ggml fix —
# see crates/voice/Cargo.toml): every binary's DT_NEEDED includes
# libtranscribe.so.0.6, which in turn needs the libggml*.so.1 family (the
# Vulkan backend is dlopen'd at runtime). They all carry RUNPATH=$ORIGIN, so
# bundling the family next to the binaries makes the package relocatable — the
# family is arch-independent (Vulkan, not CUDA), so ONE copy serves every
# variant. The libs live in the -sys crate's CMake install prefix; stale build
# dirs may exist, but the family contents are identical, so each basename is
# taken once.
HAVE_TRANS_SO=0
while IFS= read -r f; do
  # Ship only the real files, named by their SONAME. CMake also installs
  # dev-time symlinks (libX.so -> libX.so.1 -> libX.so.1.1.0), but the
  # runtime loader resolves by SONAME name only (DT_NEEDED / dlopen), so
  # symlinks add nothing to the package (and show as 0-byte files in some
  # file managers). readelf is part of binutils — present with any gcc.
  if [ -L "$f" ]; then continue; fi
  soname=$(readelf -d "$f" 2>/dev/null | sed -nE 's/.*SONAME.*\[(.*)\].*/\1/p' | head -1)
  base=${soname:-$(basename "$f")}
  if [ ! -e "$OUT_DIR/$base" ]; then
    cp -a "$f" "$OUT_DIR/$base"
    HAVE_TRANS_SO=1
  fi
done < <(find "$ROOT/target/$TARGET/$MODE/build" -path "*transcribe-cpp-sys*/out/lib/*" -name "lib*.so*" 2>/dev/null | sort)
if [ "$HAVE_TRANS_SO" -eq 1 ]; then
  echo "    -> bundled transcribe runtime ($(ls "$OUT_DIR" | grep -c '^lib.*\.so') lib*.so* entries)"
else
  echo "   (transcribe shared .so family not found — STT backend libs missing?)" >&2
fi

# ── dynamic CUDA runtime libs (CX_DYNAMIC_CUDA=1) ───────────────────────────
# The binaries DT_NEED these (RUNPATH=$ORIGIN resolves them from the package
# dir). libcublas.so.12 itself needs libcublasLt.so.12 at load time, so all
# three ship together. ~530 MiB total, ONE copy serves every variant; targets
# that already have the CUDA runtime installed can delete these files.
if [ "$CX_DYNAMIC_CUDA" = "1" ]; then
  cuda_bundled=0
  for soname in libcublas.so.12 libcublasLt.so.12 libcudart.so.12; do
    # `|| true`: find exits non-zero on missing dirs (/usr/lib64 etc.) and
    # the script runs under set -euo pipefail.
    src=$(find "/usr/lib/$(gcc -dumpmachine 2>/dev/null)" /usr/lib64 /usr/local/cuda/lib64 \
          -maxdepth 1 -name "${soname}.*" -type f 2>/dev/null | head -1 || true)
    if [ -n "$src" ] && [ ! -e "$OUT_DIR/$soname" ]; then
      cp -a "$src" "$OUT_DIR/$soname"
      cuda_bundled=1
    fi
  done
  if [ "$cuda_bundled" = 1 ]; then
    echo "    -> bundled dynamic CUDA runtime (libcublas/libcublasLt/libcudart.so.12, $(du -sh --apparent-size "$OUT_DIR" 2>/dev/null | awk '{print $1}') total)"
  else
    echo "   (CUDA runtime .so not found on build host — target must provide libcublas.so.12)" >&2
  fi
fi

cat > "$OUT_DIR/chatx.desktop" <<'DESK'
[Desktop Entry]
Name=Chatx
Comment=Realtime P2P chat
Exec=chatx
Type=Application
Categories=Network;InstantMessaging;
Icon=chatx
DESK
if [ -f "$ROOT/app-icon.png" ]; then
  install -m 0644 "$ROOT/app-icon.png" "$OUT_DIR/chatx.png"
  sed -i.bak 's#^Icon=chatx#Icon=chatx.png#' "$OUT_DIR/chatx.desktop" && rm -f "$OUT_DIR/chatx.desktop.bak"
fi

# ── what the *target* machine needs (glibc build) ──────────────────────────
echo
cat <<'EOF'
  NOTE: glibc build links shared system libraries. On the target machine:
    Debian/Ubuntu:
      apt install libxcb1 libx11-6 libxrandr2 libxkbcommon0 \
                  libwayland-client0 libpixman-1-2 libfontconfig1 libegl1 libgbm1 \
                  libvulkan1
    Fedora:
      dnf install xcb libX11 libXrandr libxkbcommon wayland libpixman-1 fontconfig libEGL libgbm vulkan-loader
    Arch:
      pacman -S libxcb libx11 libxrandr libxkbcommon wayland libpipewire vulkan-icd-loader
    (pipewire/pulseaudio optional — only needed for audio;
     libvulkan1/vulkan-loader/vulkan-icd-loader optional — only needed for the Vulkan STT backend;
     libcuda.so.1 comes with the NVIDIA driver — only needed for the CUDA LLM backend;
     libgomp1 needed for the OpenMP runtime;
     the transcribe-cpp runtime libs (libtranscribe/libggml*.so*) ship next to the binaries)
EOF
echo
echo "──────── done ────────"
ls -lh "$OUT_DIR"
echo
echo "OK. Deploy a variant to its matching GPU box: chatx_<variant> + the lib*.so* family + x-t/ in one directory."
