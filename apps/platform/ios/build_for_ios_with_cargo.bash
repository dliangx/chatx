#!/usr/bin/env bash
# Called by Xcode's shell-script build phase (see project.yml / pbxproj).
#
# Builds the Rust `chatx` binary for the current iOS SDK/arch. When we have a
# complete iOS SDK on this host, we also:
#   1. compile `apps/platform/ios/Sources/ChatxScreenCapture.m` to a .o
#   2. link that .o into the final .app binary via `-Wl,-force_load`
#   3. enable the `bridge/has-ios-shim` cargo feature so the Rust side
#      resolves the `chatx_screen_capture_*` externs (instead of falling
#      back to a no-op with a stderr warning).
#
# If the SDK is missing or stub (the current state on this Mac), the build
# still produces a working binary — the user just can't drive screen-share
# from this host and must run the build on their real dev Mac.
#
# xcodebuild exports: SDK_NAME, ARCHS, CONFIGURATION, TARGET_BUILD_DIR,
#                     EXECUTABLE_PATH, SRCROOT
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "$ROOT"

# ── pick rustup target triple ────────────────────────────────────────────────
# SDK_NAME arrives versioned from xcodebuild (e.g. `iphonesimulator27.0`,
# `iphoneos17.0`), so match on the *family* substring rather than the exact
# name. Failing this check would silently cross-build the simulator slice as
# a device slice (or worse, link the ObjC sim shim into a device binary).
SDK_FAMILY="${SDK_NAME:-iphoneos}"
case "${SDK_FAMILY}" in
  *simulator*) IS_SIM=1 ;;
  *)           IS_SIM=0 ;;
esac
if [ "${IS_SIM}" = "1" ]; then
  # rustc triple for cargo; clang needs the `-simulator` spelling (not `-sim`).
  case "${ARCHS}" in
    *arm64*)  TRIPLE="aarch64-apple-ios-sim";   CLANG_TRIPLE="arm64-apple-ios17.0-simulator" ;;
    *x86_64*) TRIPLE="x86_64-apple-ios-sim";    CLANG_TRIPLE="x86_64-apple-ios17.0-simulator" ;;
    *)        TRIPLE="aarch64-apple-ios-sim";   CLANG_TRIPLE="arm64-apple-ios17.0-simulator" ;;
  esac
else
  TRIPLE="aarch64-apple-ios"
  CLANG_TRIPLE="arm64-apple-ios17.0"
fi
echo "==> rust target: ${TRIPLE}   clang target: ${CLANG_TRIPLE}  (SDK_NAME=${SDK_FAMILY}, ARCHS=${ARCHS:-arm64})"

# ── stale-CMake-cache guard (survives Xcode / SDK upgrades) ────────────────
# When Xcode is upgraded the versioned iOS SDK dir is replaced (e.g.
# iPhoneSimulator27.2.sdk is deleted the moment 27.3 is installed). The
# vendored llama.cpp / whisper.cpp are built by CMake, which caches the
# sysroot it detected at configure time as CMAKE_OSX_SYSROOT=<versioned path>
# in CMakeCache.txt. CMake trusts that cache on every later build, so after an
# SDK upgrade the cached path points at a directory that no longer exists and
# clang is handed `-isysroot <gone>` → it cannot find *any* system header and
# dies with `fatal error: 'stdio.h' file not found`. (Host/macOS builds are
# unaffected: they resolve to the stable CommandLineTools MacOSX.sdk.)
#
# Fix: before invoking cargo, wipe any cached CMake tree whose recorded sysroot
# is gone so CMake re-configures against the current SDK. This is a no-op on
# every normal build (the sysroot exists) and only fires after an SDK upgrade.
if [ -d "$ROOT/target/$TRIPLE" ]; then
  while IFS= read -r _stale_cache; do
    [ -n "$_stale_cache" ] || continue
    _stale_sysroot="$(sed -n 's/^CMAKE_OSX_SYSROOT:PATH=//p' "$_stale_cache" | head -n1)"
    if [ -n "$_stale_sysroot" ] && [ ! -d "$_stale_sysroot" ]; then
      echo "==> wiping stale CMake cache (SDK upgraded; sysroot gone: $_stale_sysroot)"
      rm -rf "$(dirname "$_stale_cache")"
    fi
  done < <(find "$ROOT/target/$TRIPLE" -name CMakeCache.txt 2>/dev/null)
fi

# ── mode ─────────────────────────────────────────────────────────────────────
CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
if [ "${CONFIGURATION}" = "Release" ]; then
  MODE="release"
  CARGO_FLAGS="--release"
else
  MODE="debug"
  CARGO_FLAGS=""
fi

BIN_SRC="$CARGO_TARGET_DIR/$TRIPLE/$MODE/chatx"
OBJC_DIR="$ROOT/apps/platform/ios"
OBJC_SHIMS=(
  "$OBJC_DIR/Sources/ChatxScreenCapture.m"
  "$OBJC_DIR/Sources/ChatxNotify.m"
)
OBJC_OUTS=(
  "$OBJC_DIR/build/chatx_screen_capture.o"
  "$OBJC_DIR/build/chatx_notify.o"
)
SHIM_O=""
HAS_SHIM=0

# ── detect a real iOS SDK (stub SDKs ship 0 headers + no frameworks) ──────
CLANG_BIN="$(xcrun --find clang 2>/dev/null || true)"
SDK_ROOT="$(xcrun --sdk "${SDK_NAME}" --show-sdk-path 2>/dev/null || true)"
if [ -n "${CLANG_BIN}" ] && [ -n "${SDK_ROOT}" ] && [ -d "${SDK_ROOT}" ] \
   && [ -d "${SDK_ROOT}/System/Library/Frameworks/UIKit.framework" ]; then
  # Framework is present → real SDK on this host. Compile every .m shim.
  for i in "${!OBJC_SHIMS[@]}"; do
    SRC="${OBJC_SHIMS[$i]}"
    OUT="${OBJC_OUTS[$i]}"
    mkdir -p "$(dirname "$OUT")"
    if [ ! -e "$OUT" ] || [ "$SRC" -nt "$OUT" ]; then
      echo "==> clang ${CLANG_TRIPLE}  ->  ${OUT}"
      "${CLANG_BIN}" \
        -target "${CLANG_TRIPLE}" \
        -isysroot "${SDK_ROOT}" \
        -std=gnu11 \
        -fobjc-arc \
        -O2 \
        -c \
        -o "$OUT" \
        "$SRC" || { echo "✗ shim compile failed: $SRC"; exit 1; }
    fi
    if [ -z "$SHIM_O" ]; then
      SHIM_O="$OUT"
    else
      SHIM_O="$SHIM_O $OUT"
    fi
    HAS_SHIM=1
  done
  echo "✓ shims at $SHIM_O (will link + enable bridge/has-ios-shim)"
else
  echo "ℹ no real iOS SDK on this host — skipping ObjC shim, screen-share falls back to a no-op"
fi

# ── pick cargo features (bridge/has-ios-shim only when we have the shim) ─
FEATURES=""
if [ "$HAS_SHIM" = "1" ]; then
  FEATURES="--features bridge/has-ios-shim"
fi

# ── wire the shim into chatx's link ──────────────────────────────────────────
# We do NOT use RUSTFLAGS=-C link-args: that is global and would inject the
# ObjC object into EVERY dependency dylib's link (e.g. `if-watch`), which
# fails because those have no ObjC runtime. Instead we export CHATX_IOS_SHIM
# so `apps/chat/build.rs` emits `cargo:rustc-link-arg=<shim.o>` for the
# chatx bin — the object is added only to the final `chatx` executable link.
# Always export CHATX_IOS_SHIM (empty string when we have no shim), so the
# var is *visible-but-empty* in the env of every cargo invocation. chatx's
# build.rs registers it as an invalidation trigger whether set or empty, so
# the present <-> absent transition (HAS_SHIM 1<->0) always re-runs it and
# the link args come off / on correctly.
export CHATX_IOS_SHIM="${SHIM_O:-}"

REBUILD=0
if [ ! -x "$BIN_SRC" ]; then
  REBUILD=1
else
  for f in "$ROOT/apps/chat/src/main.rs" \
           "$ROOT/apps/chat/src/lib.rs" \
           "$ROOT/crates/bridge/src/lib.rs" \
           "$ROOT/crates/bridge/src/ffi.rs" \
           "$ROOT/crates/bridge/src/shim_impl.rs" \
           "$ROOT/apps/chat/build.rs" \
           "$OBJC_DIR/Sources/ChatxScreenCapture.m" \
           "$OBJC_DIR/Sources/ChatxNotify.m"; do
    if [ -e "$f" ] && [ "$f" -nt "$BIN_SRC" ]; then REBUILD=1; break; fi
  done
  # Any of the ObjC shims newer than the binary → rebuild.
  for OUT in "${OBJC_OUTS[@]}"; do
    if [ -n "$OUT" ] && [ -e "$OUT" ] && [ "$OUT" -nt "$BIN_SRC" ]; then
      REBUILD=1
    fi
  done
fi

if [ "$REBUILD" = "1" ]; then
  echo "==> cargo build -p chatx --target $TRIPLE $CARGO_FLAGS $FEATURES (CHATX_IOS_SHIM=${CHATX_IOS_SHIM:-<none>})"
  cargo build -p chatx --target "$TRIPLE" $CARGO_FLAGS $FEATURES
fi

[ -x "$BIN_SRC" ] || { echo "✗ rust binary not found: $BIN_SRC" >&2; exit 1; }

# ── X mini-app artifacts (x-t/) ─────────────────────────────────────────────
# The X extension page loads `x-t/x.canvas-demo/0.1.0/app.wasm` relative to the
# executable / cwd (see apps/chat/src/xhost.rs). Ship it inside the .app,
# next to the binary, so a signed/installed bundle is self-contained.
X_WASM="$ROOT/x-t/x.canvas-demo/0.1.0/app.wasm"
if [ ! -f "$X_WASM" ] && [ -x "$ROOT/scripts/build_x.sh" ]; then
  echo "==> building X mini-app (x-t/)"
  bash "$ROOT/scripts/build_x.sh" >/dev/null 2>&1 || true
fi

# ── install into the Xcode products dir ─────────────────────────────────────
DEST="${TARGET_BUILD_DIR}/${EXECUTABLE_PATH}"
echo "==> $BIN_SRC  ->  $DEST"
APPDIR="$(dirname "$DEST")"
mkdir -p "$APPDIR"
cp -f "$BIN_SRC" "$DEST"
chmod +x "$DEST"

if [ -f "$X_WASM" ]; then
  rm -rf "$APPDIR/x-t"
  cp -R "$ROOT/x-t" "$APPDIR/x-t"
  echo "    -> bundled x-t/ into $APPDIR ($(du -sh "$APPDIR/x-t" | awk '{print $1}'))"
else
  echo "   (x-t/x.canvas-demo artifact absent — X extension page will report missing wasm)"
fi

codesign --force --sign - "$DEST" 2>/dev/null || true
echo "✓ installed $DEST ($(du -h "$DEST" | awk '{print $1}'))"
