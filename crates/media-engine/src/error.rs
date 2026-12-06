//! Error types for the FFmpeg-backed media engine.

use std::path::PathBuf;
use thiserror::Error;

/// Errors returned during FFmpeg initialization, media probing, decoding, or seeking.
#[derive(Debug, Error)]
pub enum MediaError {
    /// Failed to locate or dynamically load a required LGPL FFmpeg DLL.
    #[error("failed to load FFmpeg runtime library '{dll}': {detail}")]
    DllLoadFailed {
        /// Versioned DLL filename (for example, `avcodec-63.dll`).
        dll: String,
        /// Platform diagnostic detail.
        detail: String,
    },

    /// Failed to open the container file at `path`.
    #[error("failed to open media file '{}': {source}", path.display())]
    FileOpenFailed {
        /// Path that failed to open.
        path: PathBuf,
        /// Underlying FFmpeg error.
        #[source]
        source: ffmpeg_next::Error,
    },

    /// Container opened cleanly but has no decodable video stream.
    #[error("media file '{}' contains no video stream", path.display())]
    NoVideoStream {
        /// Path of the opened media file.
        path: PathBuf,
    },

    /// Codec or stream parameters are unsupported or corrupt.
    #[error("unsupported or corrupt media stream ({context}): {source}")]
    UnsupportedOrCorruptStream {
        /// Operation or stream kind that failed.
        context: &'static str,
        /// Underlying FFmpeg error.
        #[source]
        source: ffmpeg_next::Error,
    },

    /// Decoding or packet demuxing failed.
    #[error("media decode failed ({context}): {source}")]
    DecodeFailed {
        /// Operation that failed.
        context: &'static str,
        /// Underlying FFmpeg error.
        #[source]
        source: ffmpeg_next::Error,
    },

    /// Seeking to a target timestamp failed.
    #[error("seek to {target_sec:.3}s failed: {source}")]
    SeekFailed {
        /// Target timestamp in seconds.
        target_sec: f64,
        /// Underlying FFmpeg error.
        #[source]
        source: ffmpeg_next::Error,
    },

    /// Initializing or running `swscale` failed.
    #[error("video scaler initialization failed: {source}")]
    ScalerInitFailed {
        /// Underlying FFmpeg error.
        #[source]
        source: ffmpeg_next::Error,
    },

    /// Initializing or running `swresample` failed.
    #[error("audio resampler initialization failed: {source}")]
    ResamplerInitFailed {
        /// Underlying FFmpeg error.
        #[source]
        source: ffmpeg_next::Error,
    },

    /// The background media worker thread exited unexpectedly.
    #[error("media worker thread disconnected")]
    WorkerDisconnected,

    /// Failed to spawn the background media worker thread.
    #[error("failed to spawn media worker thread: {source}")]
    WorkerSpawnFailed {
        /// Underlying OS thread creation error.
        #[source]
        source: std::io::Error,
    },

    /// Uncategorized FFmpeg wrapper error.
    #[error("ffmpeg error: {0}")]
    Ffmpeg(#[from] ffmpeg_next::Error),
}
