//! FFmpeg-backed media decoding, scaling, resampling, and background worker orchestration.

pub mod decoder;
pub mod error;
pub mod frame_pool;
pub mod runtime_loader;
pub mod worker;

pub use decoder::{DecodedAudioChunk, DecodedVideoBuffer, MediaDecoder, MediaMetadata};
pub use error::MediaError;
pub use frame_pool::{
    DecodedFrame, FramePublisher, FrameReceiver, MAX_VIEWPORT_HEIGHT, MAX_VIEWPORT_WIDTH,
    MIN_VIEWPORT_DIM, compute_scaled_dimensions, create_frame_channel,
};
pub use runtime_loader::{ensure_ffmpeg_loaded, is_ffmpeg_loaded};
pub use worker::{
    AtomicPlaybackTarget, AudioFrame, MediaCommand, MediaEngine, MediaStatus,
    PlaybackTargetSnapshot, RepaintCallback,
};
