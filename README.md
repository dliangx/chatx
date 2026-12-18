<h1 align="center">ChatX</h1>

A cross-platform P2P chat application written in Rust. Private messaging, group chat, voice/video calls, screen sharing, a social "moment" feed, and an **on-device AI assistant** (LLM + voice) — with end-to-end encryption and **no media server in the default path**: peers connect directly over libp2p.

## Screenshots

| Desktop | Mobile |
|---|---|
| <img src="docs/screenshots/desktop-group-chat.png" width="320" /> | <img src="docs/screenshots/mobile-group-chat.png" width="160" /> <img src="docs/screenshots/mobile-chat-list.png" width="160" /> |

## Features

- **P2P messaging** — a libp2p swarm (TCP, QUIC, mDNS, UPNP, relay) for 1:1 and group chat; end-to-end encryption, so the directory server never sees message contents
- **Voice & video calls** — WebRTC-based calls with H.264 video and cross-platform microphone capture
- **Screen sharing** — native screen capture on desktop, and ReplayKit / MediaProjection on iOS / Android
- **Media in chat** — images, voice messages (record and play), camera photos
- **Moments / Discover** — a post feed with photos, likes, comments and recommendations
- **Accounts & devices** — a local sealed keystore, device approval, multi-profile and autologin
 - **AI assistant** — local, on-device LLM copilot (no network) via `llama.cpp`/GGUF: a built-in assistant page with **persistent conversation history**, an in-chat **`@bot`** question that answers from the conversation's context and posts the reply, and a **model download manager** (resumable, pulls from the Ollama registry) — details in [`apps/bot/README.md`](apps/bot/README.md)
 - **Voice conversation** — fully on-device voice I/O for the AI assistant (no network): tap the mic to talk, and each utterance is segmented by **Silero VAD**, transcribed by **Qwen3-ASR** (llama.cpp/GGUF — Metal on Apple Silicon, Vulkan on Linux/Windows, CPU on Android), answered by the local LLM, and spoken back by **matcha** (sherpa-onnx) — with the STT/TTS/VAD models downloaded on demand and mock fallbacks when none are loaded
- **UI** — Slint, light/dark themes, and i18n (English, 中文, 日本語, Español, Français, Русский…)
- **Storage** — local SQLite database; log file under the user's home directory

## Cross-platform

One Rust codebase, shipped to every platform:

| Platform | UI backend | Output |
|---|---|---|
| macOS | Slint on Metal | native app bundle (optionally a DMG) |
| Windows | Slint on the Windows graphics stack | a single `chatx.exe` |
| Linux | Slint | native portable build |
| Android | Slint inside a thin Kotlin host | APK |
| iOS | Slint on the Skia renderer | Simulator build or signed device build |

All OS-specific I/O (camera, mic, screen, album) is abstracted behind a platform layer; each is either a portable Rust module (desktop) or a thin native shell (mobile) — see below.

### Cross-platform architecture

Chatx follows a strict three-layer split so each layer can be swapped independently:

```
┌─────────────────────────────────────────────────────────────┐
│  Native shells (thin, optional on desktop)                  │
│  Kotlin (Android)   ·   Swift/ObjC (iOS)                    │
│  camera · mic · screen · album · permissions · UI host       │
└────────────────────────────┬────────────────────────────────┘
                              │  C boundary (JNI / ObjC bridge)
                              ▼
┌─────────────────────────────────────────────────────────────┐
│  UI layer — Slint (declarative UI, single shared source)    │
│  backend: winit (desktop/iOS) · android-activity (Android)  │
│  renderer: Skia (all targets)                               │
└────────────────────────────┬────────────────────────────────┘
                              │  Rust API (images, callbacks)
                              ▼
┌─────────────────────────────────────────────────────────────┐
│  Core layer — pure Rust, no UI dependency                   │
│  chat core (P2P, end-to-end crypto, accounts, groups)        │
│  calls (WebRTC) · audio · camera · screen · storage          │
│  bubble compositor                                            │
└─────────────────────────────────────────────────────────────┘
```

- **Slint backends & renderers** — chosen at compile time via Cargo features (not probed at runtime): desktop (macOS/Windows/Linux) and iOS build on the cross-platform **winit** windowing backend, while Android builds on Slint's **android-activity** backend (a native `Activity` host). Every target renders with the **Skia** renderer — Skia drives Metal on Apple hardware, D3D/Vulkan on Windows, and Vulkan or OpenGL on Linux/Android — so the single Slint source tree compiles unchanged into the macOS app, the Windows/Linux builds and the Android/iOS libraries.
- **Slint renderers**: Slint offers several interchangeable renderers (Qt, software, FemtoVG, Vello, Skia). ChatX uses **Skia** on desktop and iOS for the broadest GPU coverage, plus a custom software compositor for chat bubbles — see below.
- **Native shell boundary**: on desktop the host is the OS itself; on mobile it's a thin Kotlin/Swift shell. The only Rust↔shell interface is a plain, dependency-free C boundary, so the same ChatX core compiles into the macOS app, the Windows executable, a Linux build and the Android/iOS shared library without code changes.

### Rendering

Chatx uses **two complementary renderers** chosen per view:

| Where | What | Why |
|---|---|---|
| Whole app | **Slint + Skia** (GPU: OpenGL / Metal / Vulkan / D3D) | Layouts, inputs, transitions, i18n, accessibility hooks; single Slint source tree |
| Chat message list | **Custom software bubble compositor** | Full Unicode shaping (CJK, RTL, bidi), emoji, line-break, per-bubble caching — independent of the GPU backend |

The bubble compositor is intentionally renderer-agnostic: a small, pure-Rust module (pure-Rust glyph rasterisation, HarfBuzz-based shaping, outline parsing, line-break and bidi layout, colour-emoji runs) that turns a message into an RGBA buffer the Slint list simply blits. Benefits:

- identical text layout on every OS (no platform text-engine differences);
- no FreeType / HarfBuzz-C / ICU C dependencies — pure-Rust shaping;
- per-bubble cache with theme/version invalidation so toggling the theme doesn't re-shape every line;
- can later target **WASM** (see Roadmap).

### Size, performance & stability

| Concern | ChatX approach |
|---|---|
| **UI performance** | Slint's reactive property system (no virtual DOM, no JS garbage collector); all background → UI updates hop onto the event loop in order (no busy-polling); chat bubbles, images and avatars are cached and only re-rendered on real changes; a single async runtime is shared across the whole process |
| **Memory** | Per-thread state keeps cross-thread locks narrow; shared render state uses a single short-held mutex, so contention stays minimal even with a long message list |
| **Stability / safety** | Written in safely-checked Rust, so memory corruption and data races — the usual crash sources in C/C++ client apps — are ruled out at compile time. Failures are handled deliberately: errors are typed and propagated, user-facing messages are human-friendly while full details go to the log file, and local account data is never lost to a transient UI bug. Every native↔Rust boundary (camera, audio, screen) follows an explicit threading contract and passes only raw buffers across, so a misbehaving OS callback can't corrupt the core. The client degrades gracefully where a platform feature is missing (e.g. no capture shim) instead of failing to build or launch. |
| **Testing / CI** | Slint's GUI test automation runs the same components as the shipped app; unit tests cover the crypto, storage and text-shaping paths |

## Security

**End-to-end encryption** — messages, files, and group secrets are encrypted client-side; the directory/relay server only sees opaque ciphertext.

- **1:1 E2E**: the two devices establish a shared secret with X25519, derive a session key with HKDF, and encrypt every message with AES-GCM
- **Group E2E**: group secrets are shared through per-member encrypted envelopes, so only approved members can decrypt
- **Accounts**: the local keystore is sealed with AES-GCM using a key derived from the password (PBKDF2, with a per-user salt and iteration count). The plaintext password never hits disk in recoverable form — autologin stores only the *derived unlock key*, never the password itself
- **Device identity**: each device holds its own Ed25519 keypair and must be explicitly approved or revoked by the account holder
- **Auth & signing**: account and device records carry Ed25519 signatures; device actions such as approval and revocation flow through the signaling server

**Local data**:

- message database, keys and media live under the user's home directory, separated per profile
- a log file records full operational detail for diagnostics

## Native integration (Android / iOS)

On mobile, the native shell (Kotlin on Android, Swift/ObjC on iOS) is a thin host; Rust stays the core. The two talk through a **stable, dependency-free C boundary**:

- **Plain C ABI** — simple exported functions taking raw byte buffers and returning an integer success code; no Rust types, traits or smart pointers ever cross the bridge.
- **Flexible pixel formats** — the shell can deliver whatever its platform naturally produces (RGBA, single-channel grey, or one of the common YUV layouts) and Rust picks the right decode path.
- **Clear threading contract** — the OS capture threads (camera, microphone, screen) push frames straight into Rust on their own threads; moving results onto the UI surface is a deliberate, explicit step.

What the native shell actually does, per OS (Rust owns everything else — networking, crypto, storage, calls):

| Concern | Android (Kotlin) | iOS (Swift/ObjC) |
|---|---|---|
| Camera | Camera2 capture → bridge in | AVFoundation shim → bridge in |
| Microphone | AudioRecord → bridge in | Core Audio directly |
| Screen share | MediaProjection + virtual display → bridge in | RPScreenRecorder shim → bridge in |
| Album picker | system photo picker | PHPicker |
| Audio playback | AudioTrack ← bridge out | Core Audio directly |
| Permissions | runtime grant/reject → bridge event | system prompts |

When the app needs a platform-specific flow (e.g. to ask the user to consent to screen sharing), it asks the shell, which runs the native request on the UI thread. The bridge degrades gracefully: if a platform feature isn't available, that feature simply switches off instead of blocking the build or launch.

## Calls & TURN

Calls are **1:1 P2P WebRTC** — the media path is DTLS-SRTP over UDP, negotiated with ICE/STUN. Signaling (SDP offer/answer, ICE candidates, hang-up) rides the same libp2p channel as chat, so it can be relayed; the **media** itself is direct peer-to-peer and never traverses the directory.

For most network pairs, NAT hole-punching (STUN-learned public addresses) is enough. The exception is the **symmetric NAT ↔ symmetric NAT** case (common on mobile CGNAT and corporate egress), where the media has no channel. An optional **TURN relay** (coturn) fixes those pairs and is entirely opt-in — with no TURN configured, behavior is the hole-punch-only path above.

**Deploying TURN**: coturn config, systemd, firewall, security trade-offs, and verification all live in [`signaling/README.md`](signaling/README.md) — section **3.5 Enabling TURN (coturn)**. In short: install coturn, point the signaling server at it with `CHATX_TURN_ADDR` + `CHATX_TURN_SECRET`, and the client picks it up automatically on login (`GET /v1/turn`) with no further client configuration.

### Roadmap — WASM as an X extension (planned)

**Detailed planning for the X mini-program runtime: [`x/README.md`](x/README.md)** — wasmer-based WASM host runtime, built-in mini-programs (pdfview / sheetview / docview / pptview / map) under `x/`, build artifacts under `x-t/`, and the mini-program management server at `x/x-m`.

Mini-programs (document viewers, map & location, later games) run in a WebAssembly sandbox **inside the native client** — loaded on demand, torn down on close. The host keeps full platform access (camera, microphone, storage, networking) and enforces capability-based permissions (network, files, geolocation, export) on each plugin:

- **Sandboxed runtime** — wasmer (Cranelift) on desktop/Android, WAMR interpreter on iOS; both behind one trait with one import ABI, so a plugin is a single `app.wasm` artifact for all platforms.
- **Why the codebase is ready for it**
  - The custom bubble compositor is renderer-agnostic, pure-Rust code — it compiles cleanly to WebAssembly and hands the host an RGBA buffer to blit into the UI.
  - The Rust↔shell boundary is already a plain-C surface with raw buffers and integer codes — the same shape as a WebAssembly import, so a WASM guest can slot in with no redesign.
  - The messaging/crypto/store core is platform-agnostic Rust; gating the few OS-specific pieces behind capability flags is the only change needed.
- **Open items to land**
  - extension manifest + loader (AppRegistry) in the client
  - capability/permission scoping on the core and the native bridge (an allowlist of what a plugin may call)
  - signed plugin distribution via `x/x-m`

## Quick start

### GUI client (macOS)

```sh
./scripts/build_osx.sh              # debug build
./scripts/build_osx.sh --release --dmg   # release, produces build/macos/Chatx.app + Chatx.dmg
```

### Other platforms

```sh
./scripts/build_linux.sh            # native Linux, or cross from macOS
./scripts/build_windows.ps1         # on Windows host → build\windows\chatx-x64-release-{cuda,vulkan}-windows.zip
./scripts/build_android.sh          # Android APK (native shell)
./scripts/build_ios.sh              # iOS Simulator / device
```

### Signaling server (optional)

The client can run against the default built-in directory, or a self-hosted one:

```sh
cargo run -p chatx-signal
```

## Development

```sh
cargo build -p chatx                # build the GUI client
cargo test                          # run tests
```

- **Toolchain**: Rust; add the target for each platform you build
- **UI**: the interface is written in Slint's declarative language (one shared source across all platforms)
- **Data**: keys, logs, the message database and media all live under the user's home directory, separated per profile

## License

MIT OR Apache-2.0
