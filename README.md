<p align="center">
  <img src="assets/logo.svg" alt="wlcast logo" width="128" height="128" />
</p>

<h1 align="center">wlcast</h1>

<p align="center">
  Core protocol, atlas packer, pluggable WebRTC &amp; <code>iroh</code> QUIC transport, headless client engine, and UniFFI SDK for <strong>wlcast</strong>.
</p>

See [ARCHITECTURE.md](ARCHITECTURE.md) for the full architecture, protocol design, and GPU/CPU dual-backend renderer.

## Ecosystem Repositories

| Repository | Role |
|---|---|
| [`wlcast/wlcast`](https://github.com/wlcast/wlcast) | **This repo** — Core crates (`proto`, `atlas`, `transport`, `core`, `ffi`) & cross-platform SDK |
| [`wlcast/wlcast-server`](https://github.com/wlcast/wlcast-server) | Linux Wayland / XWayland / X11 multi-window streaming server (`wlcast-server`) & Docker setups |
| [`wlcast/wlcast-client`](https://github.com/wlcast/wlcast-client) | Cross-platform desktop client (`wlcast` CLI, `winit` + `wgpu`/`softbuffer`) |
| [`wlcast/wlcast.github.io`](https://wlcast.github.io/) | Project website & interactive demo |

## Workspace Crates

- `crates/proto` (`wlcast-proto`): Binary `S2C`/`C2S` protocol (`postcard`) + H.264 `user_data_unregistered` SEI `layout_epoch` builder/extractor with RBSP emulation-prevention escaping.
- `crates/atlas` (`wlcast-atlas`): `SlackShelfAtlas` allocator (64px slack alignment, 16px guard padding, 5s TTL hidden-slot retention, repack + `layout_epoch` bump).
- `crates/transport` (`wlcast-transport`): Pluggable transport abstraction (`ServerTransport` trait) + **`iroh` QUIC P2P/Relay backend** (MoQ-style control bi-stream, per-frame video uni-streams, audio QUIC datagrams, and `wlcast-iroh:` connection tickets).
- `crates/core` (`wlcast-core`): Headless, zero-GUI client engine (`str0m` WebRTC + `iroh` QUIC transports, TLS/Bearer signaling, optional `audio` feature, H.264 decoders + `VideoOutputMode::EncodedAnnexB` zero-copy passthrough, and `SessionState` window/epoch state machine) shared by `wlcast-client` and native platform apps.
- `crates/ffi` (`wlcast-ffi`): Zero-GUI UniFFI bindings (`rlib` / `cdylib` / `staticlib` + `uniffi-bindgen` CLI) exposing `WlcastClient` and `WlcastEventHandler` (auto-detects both WebRTC URLs and `wlcast-iroh:` tickets) for native Swift (macOS/iOS/iPadOS), Kotlin (Android), and desktop apps.

## Quick Start

```bash
# Run all core & FFI tests across Linux / Windows / macOS
cargo test --workspace

# Verify headless wlcast-core without system audio dependencies
cargo check -p wlcast-core --no-default-features

# Generate Swift / Kotlin UniFFI bindings from wlcast-ffi
cargo build -p wlcast-ffi
cargo run -p wlcast-ffi --features bindgen-cli --bin uniffi-bindgen -- generate \
  --library target/debug/libwlcast_ffi.so --language swift --out-dir target/uniffi-swift
cargo run -p wlcast-ffi --features bindgen-cli --bin uniffi-bindgen -- generate \
  --library target/debug/libwlcast_ffi.so --language kotlin --out-dir target/uniffi-kotlin

# Package Apple XCFramework (macOS arm64 + iOS arm64 + iOS Simulator) with SwiftPM Package.swift
bash scripts/build-apple-xcframework.sh dist

# Package Android JNI (arm64-v8a + x86_64) + Kotlin bindings (requires cargo-ndk & Android NDK)
bash scripts/build-android-sdk.sh dist
```

For running the Linux streaming server or the desktop CLI client, see [`wlcast/wlcast-server`](https://github.com/wlcast/wlcast-server) and [`wlcast/wlcast-client`](https://github.com/wlcast/wlcast-client).

