# seam

Seamless WebRTC rootless multi-window forwarding in pure Rust (`smithay` + `str0m` + `winit` + `wgpu`/`softbuffer`).

See [ARCHITECTURE.md](ARCHITECTURE.md) for the full architecture, protocol design, GPU/CPU dual-backend renderer, and M0–M4 milestones.

## Status: M0 Complete

M0 implements the full end-to-end WebRTC Atlas + frame-accurate `layout_epoch` sync + dual-backend multi-window client closed loop using synthetic animated windows:

- `crates/proto`: Binary `S2C`/`C2S` protocol (`postcard`) + H.264 `user_data_unregistered` SEI `layout_epoch` builder/extractor with RBSP emulation-prevention escaping.
- `crates/atlas`: `SlackShelfAtlas` allocator (64px slack alignment, 16px guard padding, 5s TTL hidden-slot retention, repack + `layout_epoch` bump).
- `crates/server`: Synthetic multi-window animated `DemoScene` (main blue window with click ripple, green resizing window, periodic plum popup), `OpenH264Encoder`, `str0m` WebRTC session, and HTTP `POST /offer` signaling.
- `crates/client`: `str0m` WebRTC client (4 isolated DataChannels), `OpenH264Decoder`, `winit` multi-window host with 8-slot `epoch` layout ring buffer, and dual renderer backends (`WgpuRenderer` with BT.709 WGSL shader + automatic `SoftbufferRenderer` CPU fallback).

## Quick Start (M0)

```bash
# Run all unit tests + real WebRTC E2E integration test (no GPU/display required)
cargo test --no-default-features --workspace

# Typecheck full workspace including GPU (wgpu) renderer
cargo check --workspace

# Terminal 1: start the synthetic multi-window server
cargo run -p seam-server -- --listen 0.0.0.0:8080 --fps 30

# Terminal 2: launch the native multi-window client (auto GPU -> CPU fallback)
cargo run -p seam-client -- --server http://127.0.0.1:8080

# Or force CPU software rendering (no GPU required)
cargo run -p seam-client -- --server http://127.0.0.1:8080 --software
```

