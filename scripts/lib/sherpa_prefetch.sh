# Shared helper for build_*.sh scripts.
#
# `chatx-voice` (STT + TTS, on by default) links `sherpa-onnx-sys`, whose
# build.rs requires a prebuilt archive named per (target_os, target_arch) at
#   $SHERPA_ONNX_ARCHIVE_DIR/<archive>
# (SHERPA_ONNX_ARCHIVE_DIR is set in .cargo/config.toml; build.rs ERRORS if the
# file is missing — it does not fall back to a download). GitHub is slow /
# times out on many networks, so each build script prefetches its platform's
# archive up-front, through the gh-proxy mirror, before invoking cargo.
#
# The project's own model downloader (apps/chat/src/models.rs) is fast because
# it pulls many byte-ranges in parallel and retries each slice. We can't call
# it (it lives in the chat binary — exactly what we're trying to build), so we
# replicate that strategy: split the file into N byte ranges, fetch all N in
# parallel with `curl -r`, retry each slice, concatenate in order, and verify
# the total size. No-op when the archive is already present (idempotent).

# Download one byte window set [slice i, total] in N parallel `curl -r` slices.
#   $1 = url   $2 = dest   $3 = total bytes   $4 = number of slices
# Returns 0 on success (and total size verified), non-zero otherwise.
download_parallel() {
  local url="$1" dest="$2" total="$3" n="$4"
  local work; work="$(mktemp -d)"
  local i start end pids=() fail=0 pid k
  local chunk=$(( (total + n - 1) / n ))
  for ((i = 0; i < n; i++)); do
    start=$(( i * chunk ))
    end=$(( (i + 1) * chunk - 1 ))
    if (( end >= total )); then end=$(( total - 1 )); fi
    (
      local attempt
      for attempt in 1 2 3 4 5; do
        if curl -fsSL -r "${start}-${end}" -o "$work/$i" "$url"; then exit 0; fi
        sleep $(( attempt * 2 ))
      done
      echo "   ✗ slice $i (${start}-${end}) failed after 5 tries" >&2
      exit 1
    ) &
    pids+=($!)
  done
  for pid in "${pids[@]}"; do wait "$pid" || fail=1; done
  if (( fail != 0 )); then rm -rf "$work"; return 1; fi
  : > "$dest"
  for ((k = 0; k < n; k++)); do
    cat "$work/$k" >> "$dest" || { rm -rf "$work"; echo "   ✗ concat slice $k failed" >&2; return 1; }
  done
  local size
  size="$(wc -c < "$dest" | tr -d ' ')"
  rm -rf "$work"
  if [ "$size" != "$total" ]; then echo "   ✗ size mismatch: got $size, want $total" >&2; return 1; fi
  return 0
}

# Echo the sherpa-onnx archive name for (os, arch), matching
# sherpa-onnx-sys's build.rs `archive_name()` (static lib for Linux/macOS
# desktop, shared DLLs on Windows, shared xcframework for iOS, single android
# bundle).
sherpa_archive_name() {
  local os="$1" arch="$2" ver="$3"
  case "$os" in
    linux)
      if [ "$arch" = "aarch64" ]; then
        echo "sherpa-onnx-v${ver}-linux-aarch64-static-lib.tar.bz2"
      else
        echo "sherpa-onnx-v${ver}-linux-x64-static-lib.tar.bz2"
      fi ;;
    macos)
      if [ "$arch" = "aarch64" ]; then
        echo "sherpa-onnx-v${ver}-osx-arm64-static-lib.tar.bz2"
      else
        echo "sherpa-onnx-v${ver}-osx-x64-static-lib.tar.bz2"
      fi ;;
    windows)
      # crates/voice links sherpa-onnx in *shared* posture on Windows (the
      # static prebuilt uses the static CRT /MT and clashes with Rust's /MD),
      # so the shared archive is the one that must be present — the same file
      # build_windows.ps1 fetches inline.
      echo "sherpa-onnx-v${ver}-win-x64-shared-MT-Release-lib.tar.bz2" ;;
    ios)
      echo "sherpa-onnx-v${ver}-ios-shared-onnxruntime-static.xcframework.zip" ;;
    android)
      echo "sherpa-onnx-v${ver}-android.tar.bz2" ;;
    *) return 1 ;;
  esac
}

# Fetch the sherpa-onnx archive for (target_os, target_arch) into
# SHERPA_ONNX_ARCHIVE_DIR if it is not already there. Safe under `set -euo
# pipefail`. Returns non-zero (and the caller should abort) on failure.
sherpa_prefetch() {
  local target_os="$1" target_arch="$2"
  local ver dir name url path total root
  # Resolve the repo root from this file's own location (scripts/lib/..) so the
  # lookups below are absolute — callers may have `cd`'d elsewhere (e.g. the
  # iOS script moves into apps/platform/ios before building).
  root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." 2>/dev/null && pwd)"
  root="${root:-$(pwd)}"
  # Cargo.lock has a single sherpa-onnx-sys entry, so no `head` needed (which
  # can SIGPIPE a producer under `set -o pipefail`).
  ver="$(grep -A1 '^name = "sherpa-onnx-sys"' "$root/Cargo.lock" 2>/dev/null \
      | grep '^version' | sed -E 's/.*"(.*)".*/\1/')"
  ver="${ver:-2.0.3}"
  # An explicitly exported SHERPA_ONNX_ARCHIVE_DIR wins over the repo config —
  # build_linux.sh uses this to override the macOS path baked into
  # .cargo/config.toml on Linux hosts (where /Users/... can't be created).
  dir="${SHERPA_ONNX_ARCHIVE_DIR:-}"
  if [ -z "$dir" ]; then
    dir="$(grep -E '^[[:space:]]*SHERPA_ONNX_ARCHIVE_DIR' "$root/.cargo/config.toml" 2>/dev/null \
        | sed -E 's/.*"(.*)".*/\1/' | tail -n1)"
  fi
  dir="${dir:-$HOME/Downloads}"
  name="$(sherpa_archive_name "$target_os" "$target_arch" "$ver")" || {
    echo "✗ no sherpa-onnx archive mapping for $target_os/$target_arch" >&2; return 1; }
  # iOS xcframework lives under the `xcframework` release tag; everything else
  # is under the versioned release tag.
  if [ "${name##*.}" = "zip" ]; then
    url="https://gh-proxy.com/https://github.com/k2-fsa/sherpa-onnx/releases/download/xcframework/${name}"
  else
    url="https://gh-proxy.com/https://github.com/k2-fsa/sherpa-onnx/releases/download/v${ver}/${name}"
  fi
  path="$dir/$name"
  if [ -f "$path" ]; then
    echo "✔ sherpa-onnx archive present: $path"
    return 0
  fi
  mkdir -p "$dir"
  echo "▶ downloading $name (8-way parallel, via gh-proxy) → $dir"
  # Best-effort HEAD for the total size (drives slice count + size verify). If
  # it fails, fall back to a single streaming connection (still resumable by
  # the mirror) so a flaky HEAD can't block the build.
  total="$(curl -sIL --max-time 30 "$url" 2>/dev/null | tr -d '\r' \
      | awk 'tolower($0) ~ /^content-length:/{v=$2} END{print v}')" || true
  total="${total:-}"
  if [ -z "$total" ]; then
    echo "   (HEAD failed; single-stream fallback)"
    if ! curl -fL --retry 3 --retry-delay 2 --progress-bar -o "$path" "$url"; then
      rm -f "$path"; echo "✗ sherpa-onnx archive download failed: $name" >&2; return 1
    fi
  else
    if ! download_parallel "$url" "$path" "$total" 8; then
      rm -f "$path"; echo "✗ sherpa-onnx archive download failed: $name" >&2; return 1
    fi
  fi
  echo "   → $path ($(ls -lh "$path" | awk '{print $5}'))"
  return 0
}
