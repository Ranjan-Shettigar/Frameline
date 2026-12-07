# Frameline

Frameline is a Rust-based VST3, CLAP, and standalone video player for DAW workflows. It syncs video and embedded stereo audio to the host timeline while offering an independent Free-Play preview mode with trim markers and looping.

![Frameline UI](assets/frameline_ui.png)

## Features

- **DAW Timeline Sync & Offline Export:** Follows host transport play/pause, timeline position, loop wraps, stopped scrubbing, and offline audio rendering.
- **Free-Play Preview Mode:** Independent transport controls with loop toggle and draggable Start/End trim markers.
- **Embedded Stereo Audio Output:** Resamples video audio to the host sample rate with smoothed Gain (`-60 dB` to `+12 dB`) and Mute parameters.
- **GPU Video Pipeline:** FFmpeg hardware decoding (`D3D11VA` with clean software fallback) paired with `wgpu` shader-based YUV-to-RGB conversion (`NV12`, `YUV420P`, `P010`).
- **Resizable Embedded UI:** Aspect-preserving viewport with auto-hiding overlays, native file picker, and Windows drag-and-drop support.

## Workspace

| Crate | Purpose |
| :--- | :--- |
| `crates/sync-core` (`video-player-sync`) | Pure timeline, trim, and sync state machine (`forbid(unsafe_code)`) |
| `crates/media-engine` (`video-player-media`) | FFmpeg demux/decode worker, resampler, frame pool, and delay-loaded LGPL DLL loader |
| `crates/plugin` (`video-player-vst3`) | `nice-plug` VST3/CLAP/Standalone plugin, `wgpu` YUV-to-RGB presenter, and `egui` UI |
| `xtask` (`xtask`) | Release bundler and LGPL FFmpeg compliance verifier |

## Build & Bundle

Requires **Rust 1.88+** and, on Windows, an **LGPL shared FFmpeg SDK** and **LLVM/libclang**. Set `FFMPEG_DIR` and `LIBCLANG_PATH` before building (see [SPEC.md](SPEC.md) for setup details).

```powershell
# Run workspace unit and integration tests
cargo test --workspace

# Launch the standalone player
cargo run -p video-player-vst3 --bin video-player-standalone

# Bundle Frameline.vst3, Frameline.clap, Frameline.exe, and LGPL FFmpeg runtime DLLs
cargo xtask bundle video-player-vst3 --release
```

## License

Source code is licensed under `MIT OR Apache-2.0`. Packaged binaries dynamically link LGPL-licensed FFmpeg shared libraries.

