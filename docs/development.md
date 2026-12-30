# ChatX Development Workflow

> Moved from the root README's "Quick start / Development" sections, expanded with the actual behavior of each build script.

## Repository layout

| Path | Purpose |
|---|---|
| `apps/chat` | Main GUI client (Slint, cross-platform) |
| `apps/bot` | Local AI assistant (see [`apps/bot/README.md`](../apps/bot/README.md)) |
| `apps/cli` | Command-line client (see [`apps/cli/README.md`](../apps/cli/README.md)) |
| `apps/nat-probe` | NAT probe tool |
| `apps/platform` | Mobile native shells (Android Kotlin / iOS Swift) |
| `crates/*` | Core libraries (P2P, crypto, storage, voice, rendering, …) |
| `signaling` | Directory/signaling server `chatx-signal` + STUN `chatx-stun` (see [`signaling/README.md`](../signaling/README.md)) |
| `x/` | X mini-program extensions, standalone cargo workspace (see [`x/README.md`](../x/README.md)) |
| `vendor/llama-cpp-sys-2/llama.cpp` | llama.cpp git submodule (v1.2.0) |
| `scripts/` | Per-platform build scripts |
| `build/` | Build output (gitignored) |

## Environment requirements

- **Rust**: edition 2024 (requires rustc ≥ 1.85); no `rust-toolchain` file pins the version — keep it current with `rustup update`
- **Per-platform targets**: `rustup target add <triple>`, e.g. `aarch64-apple-darwin`, `aarch64-linux-android`, `wasm32-wasip1`
- **Prebuilt-binary download acceleration**: `.cargo/config.toml` routes the large skia-bindings / sherpa-onnx downloads through the gh-proxy.com mirror; `SHERPA_ONNX_ARCHIVE_DIR` points at a local directory holding the pre-downloaded sherpa-onnx archive (**note: currently a machine-specific path** — adjust it when moving to another machine)

## Build commands at a glance

### macOS desktop

```sh
./scripts/build_osx.sh                       # Debug build
./scripts/build_osx.sh --release              # Release → build/macos/Chatx.app
./scripts/build_osx.sh --release --dmg        # Also bundle Chatx.dmg
./scripts/build_osx.sh --sign "Developer ID Application: <Name> (TEAM)"
./scripts/build_osx.sh --clean                 # Wipe cargo macos artifacts first
./scripts/build_osx.sh --run                   # Build then launch
```

Pre-reqs: Xcode command-line tools (`sips`/`iconutil`), rustup + `aarch64-apple-darwin` (or x86_64).

### Linux desktop

```sh
./scripts/build_linux.sh                          # Native build (any arch)
CX_ARCH=aarch64 ./scripts/build_linux.sh           # x86_64 host cross-building ARM64 (needs cross gcc + sysroot)
LIBC=musl ./scripts/build_linux.sh                 # Static musl build
```

**Native Linux builds only** — the script deliberately provides no macOS/Windows cross path: cross-compiling the full GUI stack needs a per-target sysroot plus a dozen runtime shared libs, which is fragile and not worth maintaining. Build in a container on macOS/Windows instead:

```sh
docker run --rm -it -v "$PWD":/w -w /w rust:1-x86_64 bash -lc \
  "apt-get update && apt-get install -y pkg-config libxcb1-dev libx11-dev libxrandr-dev \
   libxkbcommon-dev libwayland-dev libpixman-1-dev libfontconfig1-dev libegl-dev \
   libgbm-dev libasound2-dev libpipewire-0.3-dev \
   && cargo build -p chatx --release && cp target/release/chatx ."
```

Output: `build/linux/chatx-<arch>-linux-<mode>.tar.gz` (glibc), containing `chatx`, the `.desktop` entry, the icon and the `x-t/` plugins.

### Windows desktop

```powershell
.\scripts\build_windows.ps1                    # Release: cuda + vulkan packages
.\scripts\build_windows.ps1 -Backend cuda       # CUDA backend only
.\scripts\build_windows.ps1 -Backend vulkan     # Vulkan backend only
```

Target `x86_64-pc-windows-msvc`, auto-detects VS C++ Build Tools via vswhere. The CUDA backend needs `nvcc` on PATH; the Vulkan backend needs `VULKAN_SDK`. Output: `build\windows\chatx-x64-release-{cuda,vulkan}-windows.zip` (chatx.exe + sherpa-onnx/onnxruntime DLLs; llama.cpp/sqlite3/skia link statically into the exe).

### Android

```sh
./scripts/build_android.sh        # release (default)
RELEASE=0 ./scripts/build_android.sh   # debug
REBUILD=1 ./scripts/build_android.sh  # force rebuild (ignore cached artifacts)
```

The script sources `.cargo/env-android.sh` automatically. Pipeline: cargo build → llvm-strip → aapt2 link (base.apk) → `zipalign -P 16 4` (16K page alignment for 16K-kernel devices) → apksigner (debug signature) → `Chatx.apk`. Linking uses `aarch64-linux-android26-clang` as configured in `.cargo/config.toml` (API ≥ 26 bionic symbols).

### iOS

```sh
./scripts/build_ios.sh                          # Simulator (Debug)
./scripts/build_ios.sh --device --team "TEAMID"  # Device (arm64, Release, signed)
./scripts/build_ios.sh --clean
./scripts/build_ios.sh --simulator "iPhone 17"
```

Pre-reqs: macOS, Xcode 15+, `rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios`. DerivedData output lands in `build/ios/DerivedData` (build cache only — not a distribution artifact).

### Signaling server (optional)

```sh
cargo run -p chatx-signal        # Run in development
./scripts/build_signal.sh        # Package x86_64-linux-gnu tar.gz
./scripts/build_signal.sh --musl # musl static build (more portable)
```

Cross-compiling from macOS needs a Linux C toolchain: `brew tap messense/macos-cross-toolchains && brew install x86_64-linux-gnu`. Deployment (coturn, systemd, firewall) is documented in [`signaling/README.md`](../signaling/README.md).

### X mini-programs (WASM)

```sh
./scripts/build_x.sh             # macOS/Linux
.\scripts\build_x.ps1            # Windows
```

Output: `x-t/<app_id>/<version>/{app.wasm,manifest.json}` (wasm32-wasip1; currently only the `canvas-demo` smoke plugin). Planning lives in [`x/README.md`](../x/README.md).

## Day-to-day development

```sh
cargo build -p chatx   # Build the GUI client
cargo test              # Run tests
```

- **UI**: the interface is written in Slint's declarative language (one shared source across all platforms)
- **Data**: keys, logs, the message database and media all live under the user's home directory, separated per profile
- **Testing / CI**: Slint GUI test automation runs the same components as the shipped app; unit tests cover the crypto, storage and text-shaping paths