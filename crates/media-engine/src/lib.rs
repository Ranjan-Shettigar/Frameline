//! FFmpeg-backed media decoding, planar GPU staging, `swscale` fallback, `swresample`, and worker.

pub mod decoder;
pub mod error;
pub mod frame_pool;
pub mod runtime_loader;
pub mod worker;

pub use decoder::{DecodedAudioChunk, DecodedVideoBuffer, MediaDecoder, MediaMetadata};
pub use error::MediaError;
pub use frame_pool::{
    DEFAULT_MAX_GPU_TEXTURE_DIM, DecodedFrame, FramePublisher, FrameReceiver, MAX_VIEWPORT_HEIGHT,
    MAX_VIEWPORT_WIDTH, MIN_VIEWPORT_DIM, VideoColorRange, VideoColorSpace, VideoFrameLayout,
    VideoPixelFormat, compute_scaled_dimensions, compute_scaled_dimensions_bounded,
    create_frame_channel,
};
pub use runtime_loader::{ensure_ffmpeg_loaded, ffmpeg_avutil_license, is_ffmpeg_loaded};
pub use worker::{
    AtomicPlaybackTarget, AudioFrame, MediaCommand, MediaEngine, MediaStatus, MediaWakeHandle,
    PlaybackTargetSnapshot, RepaintCallback,
};
