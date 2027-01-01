<p align="center">
  <img src="assets/logo.svg" alt="wlcast logo" width="128" height="128" />
</p>

<h1 align="center">wlcast</h1>

<p align="center">
  Seamless WebRTC rootless Wayland/XWayland/X11 multi-window streaming in pure Rust (<code>str0m</code> + <code>wayland-server</code> + <code>winit</code> + <code>wgpu</code>/<code>softbuffer</code>).
</p>

See [ARCHITECTURE.md](ARCHITECTURE.md) for the full architecture, protocol design, and GPU/CPU dual-backend renderer.

## Workspace Crates

- `crates/proto` (`wlcast-proto`): Binary `S2C`/`C2S` protocol (`postcard`) + H.264 `user_data_unregistered` SEI `layout_epoch` builder/extractor with RBSP emulation-prevention escaping.
- `crates/atlas` (`wlcast-atlas`): `SlackShelfAtlas` allocator (64px slack alignment, 16px guard padding, 5s TTL hidden-slot retention, repack + `layout_epoch` bump).
- `crates/transport` (`wlcast-transport`): Pluggable transport abstraction (`ServerTransport` trait) + **`iroh` QUIC P2P/Relay backend** (MoQ-style control bi-stream, per-frame video uni-streams, audio QUIC datagrams, and `wlcast-iroh:` connection tickets).
- `crates/core` (`wlcast-core`): Headless, zero-GUI client engine (`str0m` WebRTC + `iroh` QUIC transports, TLS/Bearer signaling, optional `audio` feature, H.264 decoders + `VideoOutputMode::EncodedAnnexB` zero-copy passthrough, and `SessionState` window/epoch state machine) shared by the CLI and native platform apps.
- `crates/ffi` (`wlcast-ffi`): Zero-GUI UniFFI bindings (`rlib` / `cdylib` / `staticlib` + `uniffi-bindgen` CLI) exposing `WlcastClient` and `WlcastEventHandler` (auto-detects both WebRTC URLs and `wlcast-iroh:` tickets) for native Swift (macOS/iOS/iPadOS), Kotlin (Android), and desktop apps.
- `crates/server` (`wlcast-server`): Headless Wayland / XWayland / X11 / Demo server, NVENC / OpenH264 H.264 encoder, dual-stack WebRTC (`str0m`) + `iroh` QUIC (`--iroh` / `--iroh-only`) transport, and HTTP/HTTPS `POST /offer` signaling.
- `crates/cli` (`wlcast-cli`, binary `wlcast`): Lightweight cross-platform desktop CLI built on `wlcast-core` + `winit` + `wgpu`/`softbuffer` (connects to HTTP/HTTPS WebRTC endpoints or `wlcast-iroh:` tickets).

## Quick Start

```bash
# Run all unit tests + real WebRTC E2E integration tests
cargo test --workspace

# Verify headless wlcast-core without system audio dependencies
cargo check -p wlcast-core --no-default-features

# Generate Swift / Kotlin UniFFI bindings from wlcast-ffi
cargo build -p wlcast-ffi
cargo run -p wlcast-ffi --features bindgen-cli --bin uniffi-bindgen -- generate \
  --library target/debug/libwlcast_ffi.so --language swift --out-dir target/uniffi-swift
cargo run -p wlcast-ffi --features bindgen-cli --bin uniffi-bindgen -- generate \
  --library target/debug/libwlcast_ffi.so --language kotlin --out-dir target/uniffi-kotlin

# Terminal 1: start the server (dual-stack WebRTC + iroh QUIC, or --iroh-only)
cargo run -p wlcast-server -- --listen 0.0.0.0:8080 --fps 30 --iroh

# Terminal 2: launch the desktop CLI client via WebRTC or the printed iroh ticket
cargo run -p wlcast-cli -- --server http://127.0.0.1:8080
cargo run -p wlcast-cli -- --server wlcast-iroh:<ticket>

# Or force CPU software rendering (no GPU required)
cargo run -p wlcast-cli -- --server http://127.0.0.1:8080 --software
```

