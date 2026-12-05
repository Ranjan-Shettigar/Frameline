# Frameline

Frameline is a Rust-based VST3, CLAP, and standalone video player for DAW workflows. It is designed to sync video and embedded audio to the host timeline, with a Free-Play mode for previewing.

## Features

- DAW transport sync and independent playback
- Stereo output from a video's embedded audio
- Resizable video player with file picker and drag-and-drop

## Build

Requires Rust 1.88+ and, on Windows, an LGPL shared FFmpeg SDK and LLVM/libclang. Set `FFMPEG_DIR` and `LIBCLANG_PATH` before building. See [SPEC.md](SPEC.md) for setup details.

```powershell
cargo test --workspace
cargo run -p video-player-vst3 --bin video-player-standalone
```

The workspace contains `sync-core`, `media-engine`, `plugin`, and `xtask`. Source code is licensed under MIT OR Apache-2.0.
