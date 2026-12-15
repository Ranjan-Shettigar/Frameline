//! FFmpeg demuxer, video/audio decoders, `swscale` RGBA scaler, and `swresample` stereo resampler.

use crate::error::MediaError;
use crate::frame_pool::{
    DEFAULT_MAX_GPU_TEXTURE_DIM, FramePublisher, VideoColorRange, VideoColorSpace,
    VideoFrameLayout, compute_scaled_dimensions_bounded,
};
use crate::runtime_loader::ensure_ffmpeg_loaded;
use ffmpeg_next::format::{Pixel, Sample};
use ffmpeg_next::media::Type;
use ffmpeg_next::software::{resampling, scaling};
use ffmpeg_next::util::format::sample::Type as SampleType;
use ffmpeg_next::{ChannelLayout, Packet, Rational, codec, decoder, ffi, format, frame};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use video_player_sync::{SampleRate, Seconds, TimelineEpoch};

const RECYCLABLE_BUFFER_POOL_LIMIT: usize = 2;
const SCALER_HYSTERESIS_PX: i32 = 4;
const PACKETS_PER_BATCH: usize = 4;
const AUDIO_AHEAD_MAX_PACKETS_PER_BATCH: usize = 24;
const MAX_PENDING_VIDEO_PACKETS: usize = 512;
const MAX_PENDING_AUDIO_PACKETS: usize = 128;
const MAX_SEND_EAGAIN_RETRIES: usize = 8;
const LIVE_SEEK_MAX_CHASE_AHEAD_SEC: f64 = 0.250;
const LIVE_SEEK_MAX_WALL_TIME: Duration = Duration::from_millis(90);

/// Static metadata extracted when opening a media container.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaMetadata {
    /// Source file path.
    pub path: PathBuf,
    /// Native video width in pixels.
    pub width: u32,
    /// Native video height in pixels.
    pub height: u32,
    /// Estimated average or nominal frame rate (frames per second).
    pub fps: f64,
    /// Container or video stream duration, if known.
    pub duration: Option<Seconds>,
    /// Short FFmpeg decoder name (for example, `h264`).
    pub video_codec: String,
    /// Whether an audio stream is present and decodable.
    pub has_audio: bool,
    /// Source audio sample rate in Hz, if an audio stream exists.
    pub audio_sample_rate: Option<u32>,
    /// Source audio channel count, if an audio stream exists.
    pub audio_channels: Option<u16>,
}

/// Decoded video frame staged for timed presentation (planar YUV or `swscale` RGBA8 fallback).
#[derive(Debug, Clone)]
pub struct DecodedVideoBuffer {
    /// Visible frame width in pixels.
    pub width: u32,
    /// Visible frame height in pixels.
    pub height: u32,
    /// Presentation timestamp in seconds.
    pub pts_sec: f64,
    /// Pixel format, plane offsets/strides, and color metadata.
    pub layout: VideoFrameLayout,
    /// Tightly packed planar YUV or fallback RGBA8 bytes matching `layout`.
    pub data: Vec<u8>,
}

/// Decoded and resampled stereo `f32` audio chunk staged with its starting PTS.
#[derive(Debug, Clone)]
pub struct DecodedAudioChunk {
    /// Timestamp of the first stereo frame in seconds.
    pub pts_sec: f64,
    /// Exact timeline sample index (at host sample rate) of the first stereo frame.
    pub start_sample: i64,
    /// Interleaved stereo `f32` samples (`[L0, R0, L1, R1, ...]`) at host sample rate.
    pub stereo_samples: Vec<f32>,
}

struct AudioStreamState {
    stream_index: usize,
    time_base: Rational,
    start_sec: f64,
    seek_preroll_sec: f64,
    decoder: decoder::Audio,
    resampler: Option<resampling::Context>,
    decoded_frame: frame::Audio,
    flushed_resampler: bool,
}

/// Owns all FFmpeg contexts for a single opened media file.
///
/// Must be driven from a single dedicated worker thread.
pub struct MediaDecoder {
    input: format::context::Input,
    metadata: MediaMetadata,
    video_stream_index: usize,
    video_time_base: Rational,
    video_decoder: decoder::Video,
    hw_backend: Option<&'static str>,
    video_decoded_frame: frame::Video,
    hw_staging_frame: frame::Video,
    rgba_scratch: frame::Video,
    scaler: Option<scaling::Context>,
    scaler_src: Option<(Pixel, u32, u32)>,
    scaled_size: (u32, u32),
    viewport_hint: (u32, u32),
    max_gpu_texture_dim: u32,
    host_sample_rate: SampleRate,
    audio: Option<AudioStreamState>,
    audio_trim_before_sec: Option<f64>,
    next_audio_pts_samples: Option<i64>,
    stream_start_sec: f64,
    last_video_pts_sec: Option<f64>,
    last_skipped_video_pts: Option<f64>,
    last_seek_target_sec: f64,
    packets_since_seek: u32,
    pending_video_packets: VecDeque<Packet>,
    pending_audio_packets: VecDeque<Packet>,
    demux_eof: bool,
    sent_video_eof: bool,
    sent_audio_eof: bool,
    reached_eof: bool,
}

impl MediaDecoder {
    /// Opens `path`, initializes decoders for the best video and optional audio stream,
    /// and targets `host_sample_rate` and `target_viewport` dimensions.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError`] if FFmpeg fails to load, the file cannot be opened, no video
    /// stream is present, or decoder setup fails.
    pub fn open(
        path: &Path,
        host_sample_rate: SampleRate,
        target_viewport: (u32, u32),
    ) -> Result<Self, MediaError> {
        Self::open_with_hw(path, host_sample_rate, target_viewport, true)
    }

    /// Like [`Self::open`], optionally allowing or forcing off OS hardware decode (`D3D11VA` /
    /// `VideoToolbox` / `VAAPI` / `CUDA`) for verification and software fallback testing.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError`] if FFmpeg fails to load, the file cannot be opened, no video
    /// stream is present, or decoder setup fails.
    pub fn open_with_hw(
        path: &Path,
        host_sample_rate: SampleRate,
        target_viewport: (u32, u32),
        allow_hw: bool,
    ) -> Result<Self, MediaError> {
        ensure_ffmpeg_loaded()?;

        let input = format::input(path).map_err(|source| MediaError::FileOpenFailed {
            path: path.to_path_buf(),
            source,
        })?;

        let video_stream =
            input
                .streams()
                .best(Type::Video)
                .ok_or_else(|| MediaError::NoVideoStream {
                    path: path.to_path_buf(),
                })?;
        let video_stream_index = video_stream.index();
        let video_time_base = video_stream.time_base();
        let video_params = video_stream.parameters();
        let found_codec = codec::decoder::find(video_params.id());
        let video_codec = canonical_codec_name(video_params.id(), found_codec);

        let avg_rate = video_stream.avg_frame_rate();
        let r_rate = video_stream.rate();
        let fps_rat = if avg_rate.numerator() > 0 && avg_rate.denominator() > 0 {
            avg_rate
        } else {
            r_rate
        };
        let fps = if fps_rat.numerator() > 0 && fps_rat.denominator() > 0 {
            f64::from(fps_rat.numerator()) / f64::from(fps_rat.denominator())
        } else {
            0.0
        };

        let stream_duration_ticks = video_stream.duration();
        let hw_enabled =
            allow_hw && std::env::var_os("FRAMELINE_DISABLE_HWDECODE").is_none_or(|v| v != "1");
        let (video_decoder, hw_backend) =
            open_video_decoder(&video_params, found_codec, video_time_base, hw_enabled)?;
        if let Some(backend) = hw_backend {
            tracing::info!(
                codec = %video_codec,
                hw_backend = backend,
                "opened hardware-accelerated video decoder"
            );
        }

        let width = video_decoder.width();
        let height = video_decoder.height();
        if width == 0 || height == 0 {
            return Err(MediaError::UnsupportedOrCorruptStream {
                context: "zero video dimensions",
                source: ffmpeg_next::Error::InvalidData,
            });
        }

        let duration = extract_duration(&input, stream_duration_ticks, video_time_base);

        let audio = if let Some(audio_stream) = input.streams().best(Type::Audio) {
            let audio_stream_index = audio_stream.index();
            let audio_time_base = audio_stream.time_base();
            // SAFETY: `audio_stream.as_ptr()` is a valid `AVStream` borrowed from `input`.
            let (raw_par, raw_audio_start) = unsafe {
                let raw_stream = audio_stream.as_ptr();
                ((*raw_stream).codecpar, (*raw_stream).start_time)
            };
            let audio_start_sec = if raw_audio_start != ffi::AV_NOPTS_VALUE {
                let sec = ticks_to_seconds(raw_audio_start, audio_time_base);
                if sec.is_finite() && sec.abs() < 1.0e7 {
                    sec
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let preroll_samples = if !raw_par.is_null() {
                // SAFETY: `raw_par` is non-null and owned by `audio_stream`.
                unsafe { (*raw_par).seek_preroll }.max(0)
            } else {
                0
            };
            let mut audio_ctx = codec::context::Context::from_parameters(audio_stream.parameters())
                .map_err(|source| MediaError::UnsupportedOrCorruptStream {
                    context: "audio codec context",
                    source,
                })?;
            audio_ctx.set_time_base(audio_time_base);
            audio_ctx.set_threading(codec::threading::Config::count(1));
            let mut audio_decoder = audio_ctx.decoder().audio().map_err(|source| {
                MediaError::UnsupportedOrCorruptStream {
                    context: "audio decoder",
                    source,
                }
            })?;
            audio_decoder.set_packet_time_base(audio_time_base);
            if audio_decoder.rate() == 0 || audio_decoder.channels() == 0 {
                return Err(MediaError::UnsupportedOrCorruptStream {
                    context: "invalid audio stream parameters",
                    source: ffmpeg_next::Error::InvalidData,
                });
            }
            let seek_preroll_sec =
                (f64::from(preroll_samples) / f64::from(audio_decoder.rate().max(1))).max(0.050);
            Some(AudioStreamState {
                stream_index: audio_stream_index,
                time_base: audio_time_base,
                start_sec: audio_start_sec,
                seek_preroll_sec,
                decoder: audio_decoder,
                resampler: None,
                decoded_frame: frame::Audio::empty(),
                flushed_resampler: false,
            })
        } else {
            None
        };

        let max_gpu_texture_dim = DEFAULT_MAX_GPU_TEXTURE_DIM;
        let scaled_size = compute_scaled_dimensions_bounded(
            width,
            height,
            target_viewport.0,
            target_viewport.1,
            max_gpu_texture_dim,
        );
        let metadata = MediaMetadata {
            path: path.to_path_buf(),
            width,
            height,
            fps,
            duration,
            video_codec,
            has_audio: audio.is_some(),
            audio_sample_rate: audio.as_ref().map(|a| a.decoder.rate()),
            audio_channels: audio.as_ref().map(|a| a.decoder.channels()),
        };

        // SAFETY: `input.as_ptr()` points to the live `AVFormatContext` owned by `input`;
        // `start_time` is a plain integer field read once while `input` is borrowed.
        let raw_start = unsafe { (*input.as_ptr()).start_time };
        let stream_start_sec = if raw_start != ffi::AV_NOPTS_VALUE && raw_start > 0 {
            let sec = raw_start as f64 / f64::from(ffi::AV_TIME_BASE);
            if sec < 1.0e7 { sec } else { 0.0 }
        } else {
            0.0
        };

        Ok(Self {
            input,
            metadata,
            video_stream_index,
            video_time_base,
            video_decoder,
            hw_backend,
            video_decoded_frame: frame::Video::empty(),
            hw_staging_frame: frame::Video::empty(),
            rgba_scratch: frame::Video::empty(),
            scaler: None,
            scaler_src: None,
            scaled_size,
            viewport_hint: target_viewport,
            max_gpu_texture_dim,
            host_sample_rate,
            audio,
            audio_trim_before_sec: None,
            next_audio_pts_samples: None,
            stream_start_sec,
            last_video_pts_sec: None,
            last_skipped_video_pts: None,
            last_seek_target_sec: 0.0,
            packets_since_seek: 0,
            pending_video_packets: VecDeque::new(),
            pending_audio_packets: VecDeque::new(),
            demux_eof: false,
            sent_video_eof: false,
            sent_audio_eof: false,
            reached_eof: false,
        })
    }

    /// Returns metadata for the opened media file.
    pub fn metadata(&self) -> &MediaMetadata {
        &self.metadata
    }

    /// Returns the active hardware decode backend name (for example, `"d3d11va"`), if enabled.
    pub fn hw_backend(&self) -> Option<&'static str> {
        self.hw_backend
    }

    /// Returns `true` if all streams have finished draining after container EOF.
    pub fn is_eof(&self) -> bool {
        self.reached_eof
    }

    /// Returns `true` if there is no audio stream or all audio packets and resampler state
    /// have been drained after container EOF.
    pub fn is_audio_eof(&self) -> bool {
        self.audio.is_none()
            || (self.demux_eof && self.pending_audio_packets.is_empty() && self.sent_audio_eof)
    }

    /// Returns `true` if the container still has unconsumed audio packets to demux/drain.
    pub fn can_demux_audio_ahead(&self) -> bool {
        self.audio.is_some()
            && !self.sent_audio_eof
            && (!self.demux_eof || !self.pending_audio_packets.is_empty())
            && self.pending_video_packets.len() < MAX_PENDING_VIDEO_PACKETS
    }

    /// Returns the most recently decoded (or skipped) video frame PTS in seconds.
    pub fn last_decoded_video_pts(&self) -> Option<f64> {
        self.last_video_pts_sec.or(self.last_skipped_video_pts)
    }

    /// Updates the DAW host audio sample rate, forcing resampler recreation on the next frame.
    pub fn set_host_sample_rate(&mut self, rate: SampleRate) {
        if self.host_sample_rate == rate {
            return;
        }
        self.host_sample_rate = rate;
        if let Some(audio) = &mut self.audio {
            audio.resampler = None;
        }
    }

    /// Updates the target UI viewport size; invalidates fallback `swscale` past a 4 px hysteresis.
    pub fn set_viewport_hint(&mut self, width: u32, height: u32) {
        self.viewport_hint = (width, height);
        let next_scaled = compute_scaled_dimensions_bounded(
            self.metadata.width,
            self.metadata.height,
            width,
            height,
            self.max_gpu_texture_dim,
        );
        let dw = (next_scaled.0 as i32 - self.scaled_size.0 as i32).abs();
        let dh = (next_scaled.1 as i32 - self.scaled_size.1 as i32).abs();
        if dw > SCALER_HYSTERESIS_PX || dh > SCALER_HYSTERESIS_PX {
            self.scaled_size = next_scaled;
            self.scaler = None;
        }
    }

    /// Updates the active GPU `max_texture_dimension_2d` limit before CPU `swscale` fallback triggers.
    pub fn set_max_gpu_texture_dim(&mut self, max_dim: u32) {
        let clamped = max_dim.max(256);
        if self.max_gpu_texture_dim == clamped {
            return;
        }
        self.max_gpu_texture_dim = clamped;
        self.scaler = None;
        self.scaled_size = compute_scaled_dimensions_bounded(
            self.metadata.width,
            self.metadata.height,
            self.viewport_hint.0,
            self.viewport_hint.1,
            clamped,
        );
    }

    /// Seeks the container to the nearest keyframe at or before `target` and flushes decoders.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::SeekFailed`] if FFmpeg refuses to seek the stream.
    pub fn seek(&mut self, target: Seconds) -> Result<(), MediaError> {
        // Near t = 0, seek the audio stream slightly negative so MP4/MOV/AAC containers include
        // negative-PTS priming frames (e.g. pts = -1024) required to warm up the MDCT window.
        // Skip this shortcut when audio starts noticeably later than video so opening video is kept.
        let seek_preroll_audio = self.audio.as_ref().and_then(|audio| {
            (target.as_f64() <= audio.seek_preroll_sec
                && audio.start_sec <= self.stream_start_sec + 0.100)
                .then_some((audio.stream_index, audio.time_base, audio.seek_preroll_sec))
        });
        let audio_seek_ok = if let Some((stream_idx, time_base, preroll_sec)) = seek_preroll_audio {
            let tb_num = f64::from(time_base.numerator());
            let tb_den = f64::from(time_base.denominator());
            let start_audio_ts = if tb_num > 0.0 && tb_den > 0.0 {
                ((self.stream_start_sec - preroll_sec) * tb_den / tb_num).floor() as i64
            } else {
                i64::MIN
            };
            // SAFETY: `self.input.as_mut_ptr()` is a valid opened `AVFormatContext` and
            // `stream_idx` is a valid audio stream index within it.
            let seek_rc = unsafe {
                ffi::av_seek_frame(
                    self.input.as_mut_ptr(),
                    stream_idx as i32,
                    start_audio_ts,
                    ffi::AVSEEK_FLAG_BACKWARD,
                )
            };
            seek_rc >= 0
        } else {
            false
        };

        if !audio_seek_ok {
            let ts_us = ((target.as_f64() + self.stream_start_sec) * f64::from(ffi::AV_TIME_BASE))
                .round() as i64;
            if let Err(primary_err) = self.input.seek(ts_us, ..ts_us.saturating_add(1)) {
                self.input
                    .seek(ts_us, ..)
                    .map_err(|_| MediaError::SeekFailed {
                        target_sec: target.as_f64(),
                        source: primary_err,
                    })?;
            }
        }

        self.video_decoder.flush();
        if let Some(audio) = &mut self.audio {
            audio.decoder.flush();
            audio.resampler = None;
            audio.flushed_resampler = false;
        }
        self.audio_trim_before_sec = Some(target.as_f64());
        self.next_audio_pts_samples = None;
        self.last_video_pts_sec = None;
        self.last_seek_target_sec = target.as_f64();
        self.packets_since_seek = 0;
        self.pending_video_packets.clear();
        self.pending_audio_packets.clear();
        self.demux_eof = false;
        self.sent_video_eof = false;
        self.sent_audio_eof = false;
        self.reached_eof = false;
        Ok(())
    }

    /// Seeks to `target`, decodes forward until landing on the target frame, publishes it
    /// into `frame_pub`, and optionally captures post-target audio samples into `audio_out`.
    ///
    /// Returns the landed video frame PTS in seconds (if any frame was decoded).
    ///
    /// # Errors
    ///
    /// Returns [`MediaError`] if seeking or decoding fails.
    pub fn seek_and_land(
        &mut self,
        target: Seconds,
        epoch: TimelineEpoch,
        collect_audio: bool,
        frame_pub: &mut FramePublisher,
        audio_out: &mut Vec<DecodedAudioChunk>,
        video_recycle: &mut Vec<Vec<u8>>,
    ) -> Result<Option<f64>, MediaError> {
        self.seek_and_land_inner(
            target,
            epoch,
            collect_audio,
            None,
            None,
            frame_pub,
            None,
            audio_out,
            video_recycle,
            true,
        )
    }

    /// Like [`Self::seek_and_land`], but chases `live_target_sec` (for example the live DAW
    /// playhead) while decoding so time spent seeking never becomes audio/video lag.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError`] if seeking or decoding fails.
    #[allow(clippy::too_many_arguments)]
    pub fn seek_and_land_live(
        &mut self,
        target: Seconds,
        epoch: TimelineEpoch,
        collect_audio: bool,
        live_target_sec: &dyn Fn() -> f64,
        frame_pub: &mut FramePublisher,
        audio_out: &mut Vec<DecodedAudioChunk>,
        video_recycle: &mut Vec<Vec<u8>>,
    ) -> Result<Option<f64>, MediaError> {
        self.seek_and_land_inner(
            target,
            epoch,
            collect_audio,
            Some(live_target_sec),
            None,
            frame_pub,
            None,
            audio_out,
            video_recycle,
            true,
        )
    }

    /// Interruptible seek used by the worker thread: aborts immediately if `should_abort()`
    /// becomes `true` (e.g. a newer scrub/seek arrived), caps live chasing so heavy videos
    /// never freeze, and preserves post-target frames into `video_queue_out`.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError`] if seeking or decoding fails.
    #[allow(clippy::too_many_arguments)]
    pub fn seek_and_land_interruptible(
        &mut self,
        target: Seconds,
        epoch: TimelineEpoch,
        collect_audio: bool,
        live_target_sec: Option<&dyn Fn() -> f64>,
        should_abort: &dyn Fn() -> bool,
        frame_pub: &mut FramePublisher,
        video_queue_out: &mut VecDeque<DecodedVideoBuffer>,
        audio_out: &mut Vec<DecodedAudioChunk>,
        video_recycle: &mut Vec<Vec<u8>>,
    ) -> Result<Option<f64>, MediaError> {
        self.seek_and_land_inner(
            target,
            epoch,
            collect_audio,
            live_target_sec,
            Some(should_abort),
            frame_pub,
            Some(video_queue_out),
            audio_out,
            video_recycle,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn seek_and_land_inner(
        &mut self,
        target: Seconds,
        epoch: TimelineEpoch,
        collect_audio: bool,
        live_target_sec: Option<&dyn Fn() -> f64>,
        should_abort: Option<&dyn Fn() -> bool>,
        frame_pub: &mut FramePublisher,
        mut video_queue_out: Option<&mut VecDeque<DecodedVideoBuffer>>,
        audio_out: &mut Vec<DecodedAudioChunk>,
        video_recycle: &mut Vec<Vec<u8>>,
        allow_eof_fallback: bool,
    ) -> Result<Option<f64>, MediaError> {
        if should_abort.is_some_and(|abort| abort()) {
            return Ok(None);
        }
        self.seek(target)?;
        audio_out.clear();
        self.last_skipped_video_pts = None;

        let initial_target = target.as_f64();
        let mut effective_target = initial_target;
        let max_live_target = initial_target + LIVE_SEEK_MAX_CHASE_AHEAD_SEC;
        let seek_started = Instant::now();
        let half_frame_sec = if self.metadata.fps > 1.0 {
            0.5 / self.metadata.fps
        } else {
            0.015
        };

        let mut best_video: Option<DecodedVideoBuffer> = None;
        let mut staging_video = Vec::new();
        let mut staging_audio = Vec::new();

        loop {
            if should_abort.is_some_and(|abort| abort()) {
                if let Some(prev) = best_video.take() {
                    recycle_buffer(video_recycle, prev.data);
                }
                if let Some(vq) = video_queue_out.as_deref_mut() {
                    while let Some(frame) = vq.pop_front() {
                        recycle_buffer(video_recycle, frame.data);
                    }
                }
                audio_out.clear();
                return Ok(None);
            }

            if let Some(live) = live_target_sec {
                let live_sec = live();
                if live_sec.is_finite() {
                    if live_sec + 0.050 < effective_target {
                        // If extrapolation nudged `effective_target` slightly ahead and we haven't
                        // passed `live_sec`, pull the target back cleanly; otherwise let caller re-seek.
                        let overshot = live_sec + 0.050 < initial_target
                            || best_video
                                .as_ref()
                                .is_some_and(|b| b.pts_sec > live_sec + half_frame_sec);
                        if overshot {
                            if let Some(prev) = best_video.take() {
                                recycle_buffer(video_recycle, prev.data);
                            }
                            if let Some(vq) = video_queue_out.as_deref_mut() {
                                while let Some(frame) = vq.pop_front() {
                                    recycle_buffer(video_recycle, frame.data);
                                }
                            }
                            audio_out.clear();
                            return Ok(None);
                        }
                        effective_target = live_sec.max(initial_target);
                    } else if live_sec > effective_target
                        && seek_started.elapsed() < LIVE_SEEK_MAX_WALL_TIME
                    {
                        effective_target = live_sec.min(max_live_target);
                        if self.audio_trim_before_sec.is_some() {
                            self.audio_trim_before_sec = Some(effective_target);
                        }
                    }
                }
            }

            staging_video.clear();
            staging_audio.clear();

            // Frames that end before the target are never displayed, so skip their RGBA scaling.
            let min_scale_pts = Some((effective_target - half_frame_sec).max(0.0));
            let more = self.decode_next_batch_internal(
                &mut staging_video,
                video_recycle,
                if collect_audio {
                    Some(&mut staging_audio)
                } else {
                    None
                },
                min_scale_pts,
                None,
            )?;

            if collect_audio {
                audio_out.append(&mut staging_audio);
            }

            let mut landed = false;
            for frame in staging_video.drain(..) {
                if landed {
                    if let Some(vq) = video_queue_out.as_deref_mut() {
                        vq.push_back(frame);
                    } else {
                        recycle_buffer(video_recycle, frame.data);
                    }
                    continue;
                }
                let pts = frame.pts_sec;
                if let Some(prev) = best_video.replace(frame) {
                    recycle_buffer(video_recycle, prev.data);
                }
                if pts + half_frame_sec >= effective_target {
                    landed = true;
                }
            }

            if landed || !more {
                break;
            }
        }

        if let Some(mut frame) = best_video {
            let pts_sec = frame.pts_sec;
            frame_pub.swap_video_frame(
                frame.width,
                frame.height,
                pts_sec,
                epoch,
                frame.layout,
                &mut frame.data,
            );
            recycle_buffer(video_recycle, frame.data);
            Ok(Some(pts_sec))
        } else if allow_eof_fallback && let Some(last_pts) = self.last_skipped_video_pts {
            // Seeking at/after the final frame: re-land on the last frame that was skipped.
            self.seek_and_land_inner(
                Seconds::clamped(last_pts),
                epoch,
                false,
                None,
                should_abort,
                frame_pub,
                video_queue_out,
                audio_out,
                video_recycle,
                false,
            )
        } else {
            Ok(None)
        }
    }

    /// Decodes a small batch of packets into `video_out` and `audio_out`.
    ///
    /// Returns `Ok(true)` while more packets/frames may remain, or `Ok(false)` once EOF is drained.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError`] on decoder, scaler, or resampler failures.
    pub fn decode_next_batch(
        &mut self,
        video_out: &mut Vec<DecodedVideoBuffer>,
        video_recycle: &mut Vec<Vec<u8>>,
        audio_out: &mut Vec<DecodedAudioChunk>,
    ) -> Result<bool, MediaError> {
        self.decode_next_batch_internal(video_out, video_recycle, Some(audio_out), None, None)
    }

    /// Like [`Self::decode_next_batch`], but skips RGBA scaling for video frames whose PTS is
    /// earlier than `min_video_pts_sec` (late frames that would never be shown).
    ///
    /// # Errors
    ///
    /// Returns [`MediaError`] on decoder, scaler, or resampler failures.
    pub fn decode_next_batch_skipping_before(
        &mut self,
        min_video_pts_sec: Option<f64>,
        video_out: &mut Vec<DecodedVideoBuffer>,
        video_recycle: &mut Vec<Vec<u8>>,
        audio_out: &mut Vec<DecodedAudioChunk>,
    ) -> Result<bool, MediaError> {
        self.decode_next_batch_internal(
            video_out,
            video_recycle,
            Some(audio_out),
            min_video_pts_sec,
            None,
        )
    }

    /// Like [`Self::decode_next_batch_skipping_before`], capping newly decoded video frames to
    /// `max_video_frames` while still queuing compressed video packets so audio keeps streaming.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError`] on decoder, scaler, or resampler failures.
    pub fn decode_next_batch_with_budget(
        &mut self,
        min_video_pts_sec: Option<f64>,
        max_video_frames: Option<usize>,
        video_out: &mut Vec<DecodedVideoBuffer>,
        video_recycle: &mut Vec<Vec<u8>>,
        audio_out: &mut Vec<DecodedAudioChunk>,
    ) -> Result<bool, MediaError> {
        self.decode_next_batch_internal(
            video_out,
            video_recycle,
            Some(audio_out),
            min_video_pts_sec,
            max_video_frames,
        )
    }

    /// Demuxes and decodes only audio packets into `audio_out`, dropping video packets cleanly.
    ///
    /// Used during offline DAW bounces (`ProcessMode::Offline`) so faster-than-real-time audio
    /// exports never stall on unnecessary video decoding.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError`] on demux, audio decoder, or resampler failures.
    pub fn decode_next_audio_only_batch(
        &mut self,
        audio_out: &mut Vec<DecodedAudioChunk>,
    ) -> Result<bool, MediaError> {
        if self.is_audio_eof() {
            return Ok(false);
        }

        // Discard queued compressed video packets so memory stays bounded during long offline renders.
        self.pending_video_packets.clear();

        let initial_a = audio_out.len();

        if !self.pending_audio_packets.is_empty() {
            let mut steps = 0_usize;
            while steps < AUDIO_AHEAD_MAX_PACKETS_PER_BATCH {
                let Some(pkt) = self.pending_audio_packets.pop_front() else {
                    break;
                };
                self.send_and_drain_audio_packet(&pkt, Some(audio_out))?;
                steps += 1;
            }
        }

        if self.demux_eof && self.pending_audio_packets.is_empty() && !self.sent_audio_eof {
            self.sent_audio_eof = true;
            if let Some(audio) = &mut self.audio {
                let _ = audio.decoder.send_eof();
            }
            self.drain_audio_frames(Some(audio_out))?;
            self.flush_audio_resampler(Some(audio_out))?;
            self.update_reached_eof();
            return Ok(false);
        }

        for _ in 0..AUDIO_AHEAD_MAX_PACKETS_PER_BATCH {
            if self.demux_eof {
                break;
            }

            let mut packet = Packet::empty();
            match packet.read(&mut self.input) {
                Ok(()) => {
                    let stream_idx = packet.stream();
                    if self
                        .audio
                        .as_ref()
                        .is_some_and(|a| a.stream_index == stream_idx)
                    {
                        self.send_and_drain_audio_packet(&packet, Some(audio_out))?;
                    }
                }
                Err(ffmpeg_next::Error::Eof) => {
                    self.demux_eof = true;
                    if self.pending_audio_packets.is_empty() && !self.sent_audio_eof {
                        self.sent_audio_eof = true;
                        if let Some(audio) = &mut self.audio {
                            let _ = audio.decoder.send_eof();
                        }
                        self.drain_audio_frames(Some(audio_out))?;
                        self.flush_audio_resampler(Some(audio_out))?;
                    }
                    break;
                }
                Err(source) => {
                    return Err(MediaError::DecodeFailed {
                        context: "reading packet",
                        source,
                    });
                }
            }

            if audio_out.len() > initial_a {
                break;
            }
        }

        self.update_reached_eof();
        Ok(!self.is_audio_eof())
    }

    fn update_reached_eof(&mut self) {
        self.reached_eof = self.demux_eof
            && self.pending_video_packets.is_empty()
            && self.pending_audio_packets.is_empty()
            && self.sent_video_eof
            && (self.audio.is_none() || self.sent_audio_eof);
    }

    fn decode_next_batch_internal(
        &mut self,
        video_out: &mut Vec<DecodedVideoBuffer>,
        video_recycle: &mut Vec<Vec<u8>>,
        mut audio_out: Option<&mut Vec<DecodedAudioChunk>>,
        min_video_pts_sec: Option<f64>,
        max_video_frames: Option<usize>,
    ) -> Result<bool, MediaError> {
        if self.reached_eof {
            return Ok(false);
        }

        let initial_v = video_out.len();
        let initial_a = audio_out.as_ref().map_or(0, |a| a.len());
        let max_video_cap =
            max_video_frames.map_or(usize::MAX, |limit| initial_v.saturating_add(limit));

        // 0) Drain any audio packets buffered while paused scrubbing before demuxing more.
        if audio_out.is_some() && !self.pending_audio_packets.is_empty() {
            let mut steps = 0_usize;
            while steps < AUDIO_AHEAD_MAX_PACKETS_PER_BATCH {
                let Some(pkt) = self.pending_audio_packets.pop_front() else {
                    break;
                };
                self.send_and_drain_audio_packet(&pkt, audio_out.as_deref_mut())?;
                steps += 1;
            }
        }

        // 1) Drain queued compressed video packets first whenever the video queue has room.
        if video_out.len() < max_video_cap && !self.pending_video_packets.is_empty() {
            let mut steps = 0_usize;
            let step_limit = PACKETS_PER_BATCH.max(8);
            while video_out.len() < max_video_cap && steps < step_limit {
                let Some(pkt) = self.pending_video_packets.pop_front() else {
                    break;
                };
                self.send_and_drain_video_packet(
                    &pkt,
                    video_out,
                    video_recycle,
                    min_video_pts_sec,
                )?;
                steps += 1;
            }
        }

        // 2) Flush decoders once container reached EOF and queued packets are fed.
        if self.demux_eof
            && self.pending_audio_packets.is_empty()
            && !self.sent_audio_eof
            && audio_out.is_some()
        {
            self.sent_audio_eof = true;
            if let Some(audio) = &mut self.audio {
                let _ = audio.decoder.send_eof();
            }
            self.drain_audio_frames(audio_out.as_deref_mut())?;
            self.flush_audio_resampler(audio_out.as_deref_mut())?;
        }
        if self.demux_eof
            && self.pending_video_packets.is_empty()
            && !self.sent_video_eof
            && video_out.len() < max_video_cap
        {
            self.sent_video_eof = true;
            let _ = self.video_decoder.send_eof();
            self.drain_video_frames(video_out, video_recycle, min_video_pts_sec)?;
        }

        if video_out.len() > initial_v {
            self.update_reached_eof();
            return Ok(!self.reached_eof);
        }

        // 3) Demux fresh packets: decode video up to `max_video_cap`, queue overflow video packets
        // in compressed form so chunk-interleaved containers never starve audio decoding.
        let max_demux_steps = if max_video_frames == Some(0) {
            AUDIO_AHEAD_MAX_PACKETS_PER_BATCH
        } else {
            PACKETS_PER_BATCH
        };

        for _ in 0..max_demux_steps {
            if self.demux_eof {
                break;
            }
            let can_decode_video =
                video_out.len() < max_video_cap && self.pending_video_packets.is_empty();
            let can_queue_video = self.pending_video_packets.len() < MAX_PENDING_VIDEO_PACKETS;
            if video_out.len() >= max_video_cap
                && (!can_queue_video
                    || audio_out.is_none()
                    || self.audio.is_none()
                    || self.sent_audio_eof)
            {
                break;
            }

            let mut packet = Packet::empty();
            match packet.read(&mut self.input) {
                Ok(()) => {
                    let stream_idx = packet.stream();
                    if stream_idx == self.video_stream_index {
                        if can_decode_video {
                            self.send_and_drain_video_packet(
                                &packet,
                                video_out,
                                video_recycle,
                                min_video_pts_sec,
                            )?;
                        } else if can_queue_video {
                            self.pending_video_packets.push_back(packet);
                        }
                    } else if let Some(audio_tb) = self
                        .audio
                        .as_ref()
                        .filter(|a| a.stream_index == stream_idx)
                        .map(|a| a.time_base)
                    {
                        if audio_out.is_some() {
                            if self.pending_audio_packets.is_empty() {
                                self.send_and_drain_audio_packet(
                                    &packet,
                                    audio_out.as_deref_mut(),
                                )?;
                            } else if self.pending_audio_packets.len() < MAX_PENDING_AUDIO_PACKETS {
                                self.pending_audio_packets.push_back(packet);
                            }
                        } else {
                            // Paused scrub (`collect_audio = false`): skip pre-target audio packets
                            // completely and preserve near/post-target packets compressed for idle prefill.
                            let keep = match (
                                self.audio_trim_before_sec,
                                packet.pts().or_else(|| packet.dts()),
                            ) {
                                (Some(trim), Some(ts)) => {
                                    let pkt_sec = (ticks_to_seconds(ts, audio_tb)
                                        - self.stream_start_sec)
                                        .max(0.0);
                                    pkt_sec + 0.060 >= trim
                                }
                                _ => true,
                            };
                            if keep && self.pending_audio_packets.len() < MAX_PENDING_AUDIO_PACKETS
                            {
                                self.pending_audio_packets.push_back(packet);
                            }
                        }
                    }
                }
                Err(ffmpeg_next::Error::Eof) => {
                    self.demux_eof = true;
                    if self.pending_audio_packets.is_empty()
                        && !self.sent_audio_eof
                        && audio_out.is_some()
                    {
                        self.sent_audio_eof = true;
                        if let Some(audio) = &mut self.audio {
                            let _ = audio.decoder.send_eof();
                        }
                        self.drain_audio_frames(audio_out.as_deref_mut())?;
                        self.flush_audio_resampler(audio_out.as_deref_mut())?;
                    }
                    if self.pending_video_packets.is_empty()
                        && video_out.len() < max_video_cap
                        && !self.sent_video_eof
                    {
                        self.sent_video_eof = true;
                        let _ = self.video_decoder.send_eof();
                        self.drain_video_frames(video_out, video_recycle, min_video_pts_sec)?;
                    }
                    break;
                }
                Err(err) => {
                    return Err(MediaError::DecodeFailed {
                        context: "reading packet",
                        source: err,
                    });
                }
            }

            let produced_video = video_out.len() > initial_v;
            let produced_audio = audio_out.as_ref().is_some_and(|a| a.len() > initial_a);
            if produced_video || produced_audio {
                break;
            }
        }

        self.update_reached_eof();
        Ok(!self.reached_eof)
    }

    fn send_and_drain_video_packet(
        &mut self,
        packet: &Packet,
        video_out: &mut Vec<DecodedVideoBuffer>,
        video_recycle: &mut Vec<Vec<u8>>,
        min_scale_pts_sec: Option<f64>,
    ) -> Result<(), MediaError> {
        let mut retried_after_sw_fallback = false;
        loop {
            let mut batch_res = Ok(());
            self.packets_since_seek = self.packets_since_seek.saturating_add(1);
            for _ in 0..MAX_SEND_EAGAIN_RETRIES {
                match self.video_decoder.send_packet(packet) {
                    Ok(()) => {
                        batch_res =
                            self.drain_video_frames(video_out, video_recycle, min_scale_pts_sec);
                        break;
                    }
                    Err(err) if is_eagain(&err) => {
                        if let Err(err) =
                            self.drain_video_frames(video_out, video_recycle, min_scale_pts_sec)
                        {
                            batch_res = Err(err);
                            break;
                        }
                    }
                    Err(source) => {
                        batch_res = Err(MediaError::DecodeFailed {
                            context: "sending video packet",
                            source,
                        });
                        break;
                    }
                }
            }
            match batch_res {
                Ok(()) => return Ok(()),
                Err(err) if self.hw_backend.is_some() && !retried_after_sw_fallback => {
                    tracing::warn!(
                        error = %err,
                        hw_backend = self.hw_backend,
                        "hardware video decode failed at runtime; falling back to software decoder"
                    );
                    retried_after_sw_fallback = true;
                    for frame in video_out.drain(..) {
                        recycle_buffer(video_recycle, frame.data);
                    }
                    // If `fallback_to_software_decoder()` rewound via `seek()`, return cleanly so
                    // normal demuxing resumes from the keyframe instead of re-sending a stale packet.
                    if self.fallback_to_software_decoder()? {
                        return Ok(());
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn fallback_to_software_decoder(&mut self) -> Result<bool, MediaError> {
        let stream = self.input.stream(self.video_stream_index).ok_or_else(|| {
            MediaError::NoVideoStream {
                path: self.metadata.path.clone(),
            }
        })?;
        let params = stream.parameters();
        let found_codec = codec::decoder::find(params.id());
        let (sw_decoder, _) =
            open_video_decoder(&params, found_codec, self.video_time_base, false)?;
        self.video_decoder = sw_decoder;
        self.hw_backend = None;
        unref_video_frame(&mut self.video_decoded_frame);
        unref_video_frame(&mut self.hw_staging_frame);
        self.scaler = None;
        self.scaler_src = None;
        if let Some(last_pts) = self.last_video_pts_sec {
            let _ = self.seek(Seconds::clamped(last_pts));
            Ok(true)
        } else if self.packets_since_seek > 1 {
            // Rewind to the active seek anchor if HW decoder already consumed earlier keyframe packets.
            let _ = self.seek(Seconds::clamped(self.last_seek_target_sec));
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn send_and_drain_audio_packet(
        &mut self,
        packet: &Packet,
        mut audio_out: Option<&mut Vec<DecodedAudioChunk>>,
    ) -> Result<(), MediaError> {
        for _ in 0..MAX_SEND_EAGAIN_RETRIES {
            let send_res = match &mut self.audio {
                Some(audio) => audio.decoder.send_packet(packet),
                None => return Ok(()),
            };
            match send_res {
                Ok(()) => return self.drain_audio_frames(audio_out.as_deref_mut()),
                Err(err) if is_eagain(&err) => {
                    self.drain_audio_frames(audio_out.as_deref_mut())?;
                }
                Err(source) => {
                    return Err(MediaError::DecodeFailed {
                        context: "sending audio packet",
                        source,
                    });
                }
            }
        }
        Ok(())
    }

    fn drain_video_frames(
        &mut self,
        video_out: &mut Vec<DecodedVideoBuffer>,
        video_recycle: &mut Vec<Vec<u8>>,
        min_scale_pts_sec: Option<f64>,
    ) -> Result<(), MediaError> {
        loop {
            match self
                .video_decoder
                .receive_frame(&mut self.video_decoded_frame)
            {
                Ok(()) => {
                    let default_step = if self.metadata.fps > 1.0 {
                        1.0 / self.metadata.fps
                    } else {
                        1.0 / 30.0
                    };
                    let raw_pts = self
                        .video_decoded_frame
                        .timestamp()
                        .or_else(|| self.video_decoded_frame.pts())
                        .map(|ts| {
                            (ticks_to_seconds(ts, self.video_time_base) - self.stream_start_sec)
                                .max(0.0)
                        });
                    let frame_pts = raw_pts.unwrap_or_else(|| {
                        self.last_video_pts_sec
                            .map_or(0.0, |prev| prev + default_step)
                    });
                    self.last_video_pts_sec = Some(frame_pts);

                    if min_scale_pts_sec.is_some_and(|min_pts| frame_pts < min_pts) {
                        self.last_skipped_video_pts = Some(
                            self.last_skipped_video_pts
                                .map_or(frame_pts, |prev| prev.max(frame_pts)),
                        );
                        unref_video_frame(&mut self.video_decoded_frame);
                        continue;
                    }

                    let converted = self.scale_current_video_frame(frame_pts, video_recycle)?;
                    video_out.push(converted);
                }
                Err(err) if is_eagain_or_eof(&err) => return Ok(()),
                Err(source) => {
                    return Err(MediaError::DecodeFailed {
                        context: "receiving video frame",
                        source,
                    });
                }
            }
        }
    }

    fn scale_current_video_frame(
        &mut self,
        pts_sec: f64,
        video_recycle: &mut Vec<Vec<u8>>,
    ) -> Result<DecodedVideoBuffer, MediaError> {
        let res = if is_hw_video_frame(&self.video_decoded_frame) {
            transfer_hw_frame_to_cpu(&self.video_decoded_frame, &mut self.hw_staging_frame)?;
            unref_video_frame(&mut self.video_decoded_frame);
            convert_cpu_video_frame(
                &self.hw_staging_frame,
                &mut self.scaler,
                &mut self.scaler_src,
                &mut self.rgba_scratch,
                &mut self.scaled_size,
                self.viewport_hint,
                self.max_gpu_texture_dim,
                pts_sec,
                video_recycle,
            )
        } else {
            convert_cpu_video_frame(
                &self.video_decoded_frame,
                &mut self.scaler,
                &mut self.scaler_src,
                &mut self.rgba_scratch,
                &mut self.scaled_size,
                self.viewport_hint,
                self.max_gpu_texture_dim,
                pts_sec,
                video_recycle,
            )
        };
        if self.hw_backend.is_some() {
            unref_video_frame(&mut self.video_decoded_frame);
        }
        res
    }

    fn drain_audio_frames(
        &mut self,
        mut audio_out: Option<&mut Vec<DecodedAudioChunk>>,
    ) -> Result<(), MediaError> {
        let Some(audio) = &mut self.audio else {
            return Ok(());
        };

        loop {
            match audio.decoder.receive_frame(&mut audio.decoded_frame) {
                Ok(()) => {
                    let Some(out_vec) = audio_out.as_deref_mut() else {
                        continue;
                    };
                    if audio.decoded_frame.samples() == 0 {
                        continue;
                    }

                    let frame_pts = audio
                        .decoded_frame
                        .timestamp()
                        .or_else(|| audio.decoded_frame.pts())
                        .map_or(0.0, |ts| ticks_to_seconds(ts, audio.time_base))
                        - self.stream_start_sec;

                    let src_fmt = audio.decoded_frame.format();
                    if src_fmt == Sample::None {
                        continue;
                    }
                    let src_rate = if audio.decoded_frame.rate() > 0 {
                        audio.decoded_frame.rate()
                    } else {
                        audio.decoder.rate()
                    };
                    let frame_dur_est =
                        audio.decoded_frame.samples() as f64 / f64::from(src_rate.max(1));
                    if self
                        .audio_trim_before_sec
                        .is_some_and(|trim| frame_pts + frame_dur_est + 0.005 <= trim)
                    {
                        continue;
                    }
                    let src_layout = if !audio.decoded_frame.channel_layout().is_empty() {
                        audio.decoded_frame.channel_layout()
                    } else if !audio.decoder.channel_layout().is_empty() {
                        audio.decoder.channel_layout()
                    } else {
                        ChannelLayout::default(i32::from(audio.decoder.channels().max(1)))
                    };

                    let rebuild_resampler = audio.resampler.as_ref().is_none_or(|r| {
                        let input_def = r.input();
                        input_def.format != src_fmt
                            || input_def.channel_layout != src_layout
                            || input_def.rate != src_rate
                            || r.output().rate != self.host_sample_rate.as_u32()
                    });
                    if rebuild_resampler {
                        let ctx = resampling::Context::get(
                            src_fmt,
                            src_layout,
                            src_rate,
                            Sample::F32(SampleType::Packed),
                            ChannelLayout::STEREO,
                            self.host_sample_rate.as_u32(),
                        )
                        .map_err(|source| MediaError::ResamplerInitFailed { source })?;
                        audio.resampler = Some(ctx);
                    }

                    let Some(resampler) = &mut audio.resampler else {
                        continue;
                    };

                    let pre_delay_samples = resampler.delay().map_or(0, |d| d.output.max(0));
                    let out_pts =
                        frame_pts - (pre_delay_samples as f64) / self.host_sample_rate.as_f64();

                    let dst_cap = ((audio.decoded_frame.samples() as u64
                        * u64::from(self.host_sample_rate.as_u32()))
                    .div_ceil(u64::from(src_rate.max(1)))
                        + 64) as usize;
                    let mut out_frame = frame::Audio::new(
                        Sample::F32(SampleType::Packed),
                        dst_cap,
                        ChannelLayout::STEREO,
                    );
                    resampler
                        .run(&audio.decoded_frame, &mut out_frame)
                        .map_err(|source| MediaError::ResamplerInitFailed { source })?;

                    push_resampled_audio_frame(
                        &out_frame,
                        out_pts,
                        self.host_sample_rate,
                        &mut self.audio_trim_before_sec,
                        &mut self.next_audio_pts_samples,
                        out_vec,
                    );
                }
                Err(err) if is_eagain_or_eof(&err) => return Ok(()),
                Err(source) => {
                    return Err(MediaError::DecodeFailed {
                        context: "receiving audio frame",
                        source,
                    });
                }
            }
        }
    }

    fn flush_audio_resampler(
        &mut self,
        audio_out: Option<&mut Vec<DecodedAudioChunk>>,
    ) -> Result<(), MediaError> {
        let Some(audio) = &mut self.audio else {
            return Ok(());
        };
        if audio.flushed_resampler {
            return Ok(());
        }
        audio.flushed_resampler = true;

        let Some(resampler) = &mut audio.resampler else {
            return Ok(());
        };
        let Some(out_vec) = audio_out else {
            return Ok(());
        };

        let mut flush_frame =
            frame::Audio::new(Sample::F32(SampleType::Packed), 2048, ChannelLayout::STEREO);
        while let Some(_delay) = resampler
            .flush(&mut flush_frame)
            .map_err(|source| MediaError::ResamplerInitFailed { source })?
        {
            if flush_frame.samples() == 0 {
                break;
            }
            let tail_pts = self
                .next_audio_pts_samples
                .map(|s| s as f64 / self.host_sample_rate.as_f64())
                .unwrap_or_else(|| self.metadata.duration.map_or(0.0, Seconds::as_f64));
            push_resampled_audio_frame(
                &flush_frame,
                tail_pts,
                self.host_sample_rate,
                &mut self.audio_trim_before_sec,
                &mut self.next_audio_pts_samples,
                out_vec,
            );
            flush_frame =
                frame::Audio::new(Sample::F32(SampleType::Packed), 2048, ChannelLayout::STEREO);
        }
        if flush_frame.samples() > 0 {
            let tail_pts = self
                .next_audio_pts_samples
                .map(|s| s as f64 / self.host_sample_rate.as_f64())
                .unwrap_or_else(|| self.metadata.duration.map_or(0.0, Seconds::as_f64));
            push_resampled_audio_frame(
                &flush_frame,
                tail_pts,
                self.host_sample_rate,
                &mut self.audio_trim_before_sec,
                &mut self.next_audio_pts_samples,
                out_vec,
            );
        }
        Ok(())
    }
}

/// Returns an unused frame buffer back to the caller's pool up to the cap.
pub fn recycle_buffer(pool: &mut Vec<Vec<u8>>, mut buf: Vec<u8>) {
    if pool.len() < RECYCLABLE_BUFFER_POOL_LIMIT {
        buf.clear();
        pool.push(buf);
    }
}

fn take_recycled_buffer(pool: &mut Vec<Vec<u8>>, total_bytes: usize) -> Vec<u8> {
    let mut buf = pool.pop().unwrap_or_default();
    if buf.capacity() > total_bytes.saturating_mul(2) {
        buf.clear();
        buf.shrink_to(total_bytes);
    }
    buf.resize(total_bytes, 0);
    buf
}

fn extract_color_metadata(
    raw_frame: *const ffi::AVFrame,
    src_fmt: Pixel,
    src_h: u32,
) -> (VideoColorSpace, VideoColorRange) {
    // SAFETY: `raw_frame` points to the live `AVFrame` owned by `self.video_decoded_frame`
    // for the duration of this call.
    let (raw_spc, raw_range) = unsafe { ((*raw_frame).colorspace, (*raw_frame).color_range) };

    let color_space = match raw_spc {
        ffi::AVColorSpace::AVCOL_SPC_BT470BG
        | ffi::AVColorSpace::AVCOL_SPC_SMPTE170M
        | ffi::AVColorSpace::AVCOL_SPC_SMPTE240M => VideoColorSpace::Bt601,
        ffi::AVColorSpace::AVCOL_SPC_BT2020_NCL | ffi::AVColorSpace::AVCOL_SPC_BT2020_CL => {
            VideoColorSpace::Bt2020
        }
        ffi::AVColorSpace::AVCOL_SPC_BT709 => VideoColorSpace::Bt709,
        _ if src_h < 720 => VideoColorSpace::Bt601,
        _ => VideoColorSpace::Bt709,
    };

    let color_range = match raw_range {
        ffi::AVColorRange::AVCOL_RANGE_JPEG => VideoColorRange::Full,
        ffi::AVColorRange::AVCOL_RANGE_MPEG => VideoColorRange::Limited,
        _ if matches!(src_fmt, Pixel::YUVJ420P) => VideoColorRange::Full,
        _ => VideoColorRange::Limited,
    };

    (color_space, color_range)
}

fn copy_strided_plane_rows(
    src_ptr: *const u8,
    src_linesize: i32,
    row_bytes: usize,
    rows: u32,
    dst: &mut [u8],
) -> bool {
    if src_ptr.is_null() || src_linesize <= 0 {
        return false;
    }
    let src_stride = src_linesize as usize;
    if src_stride < row_bytes {
        return false;
    }
    let rows_usize = rows as usize;
    let Some(expected_len) = row_bytes.checked_mul(rows_usize) else {
        return false;
    };
    if dst.len() < expected_len {
        return false;
    }

    for y in 0..rows_usize {
        // SAFETY: `src_ptr` belongs to an active decoded `AVFrame` plane with valid stride
        // `src_stride >= row_bytes` for all `0..rows_usize`.
        let src_row = unsafe { std::slice::from_raw_parts(src_ptr.add(y * src_stride), row_bytes) };
        let dst_start = y * row_bytes;
        dst[dst_start..dst_start + row_bytes].copy_from_slice(src_row);
    }
    true
}

fn pack_native_yuv_frame(
    frame: &frame::Video,
    src_fmt: Pixel,
    src_w: u32,
    src_h: u32,
    max_gpu_texture_dim: u32,
    pts_sec: f64,
    video_recycle: &mut Vec<Vec<u8>>,
) -> Option<DecodedVideoBuffer> {
    if src_w > max_gpu_texture_dim || src_h > max_gpu_texture_dim {
        return None;
    }

    // SAFETY: `frame` is an initialized `frame::Video` borrowed for the duration of this call.
    let raw = unsafe { frame.as_ptr() };
    let (color_space, color_range) = extract_color_metadata(raw, src_fmt, src_h);
    let layout = match src_fmt {
        Pixel::NV12 => VideoFrameLayout::nv12(src_w, src_h, color_space, color_range),
        Pixel::YUV420P | Pixel::YUVJ420P => {
            VideoFrameLayout::yuv420p(src_w, src_h, color_space, color_range)
        }
        Pixel::P010LE => VideoFrameLayout::p010(src_w, src_h, color_space, color_range),
        _ => return None,
    };

    let total_bytes = layout.required_buffer_bytes(src_w, src_h)?;
    // SAFETY: `raw` is a valid non-null `AVFrame` borrowed from `frame`.
    let (planes, linesizes) = unsafe { ((*raw).data, (*raw).linesize) };

    let mut data = take_recycled_buffer(video_recycle, total_bytes);
    for plane_idx in 0..layout.plane_count() {
        let (_, rows, row_bytes) = layout.plane_dimensions(src_w, src_h, plane_idx)?;
        let offset = layout.plane_offsets[plane_idx];
        let plane_len = row_bytes.checked_mul(rows as usize)?;
        let dst_slice = data.get_mut(offset..offset + plane_len)?;
        if !copy_strided_plane_rows(
            planes[plane_idx],
            linesizes[plane_idx],
            row_bytes,
            rows,
            dst_slice,
        ) {
            recycle_buffer(video_recycle, data);
            return None;
        }
    }

    Some(DecodedVideoBuffer {
        width: src_w,
        height: src_h,
        pts_sec,
        layout,
        data,
    })
}

fn push_resampled_audio_frame(
    out_frame: &frame::Audio,
    frame_pts: f64,
    host_sample_rate: SampleRate,
    trim_before_sec: &mut Option<f64>,
    next_pts_samples: &mut Option<i64>,
    out_vec: &mut Vec<DecodedAudioChunk>,
) {
    let n_samples = out_frame.samples();
    if n_samples == 0 || out_frame.planes() == 0 {
        return;
    }

    let raw = out_frame.data(0);
    let expected_bytes = n_samples * 2 * std::mem::size_of::<f32>();
    let valid = &raw[..expected_bytes.min(raw.len())];
    let total_stereo_frames = valid.len() / (2 * std::mem::size_of::<f32>());
    if total_stereo_frames == 0 {
        return;
    }

    let frame_dur_sec = total_stereo_frames as f64 / host_sample_rate.as_f64();
    let mut skip_frames = 0_usize;
    let mut chunk_pts = frame_pts;

    let effective_trim = trim_before_sec.or_else(|| (frame_pts < 0.0).then_some(0.0));
    if let Some(target_sec) = effective_trim {
        if frame_pts + frame_dur_sec <= target_sec {
            return;
        }
        if frame_pts < target_sec {
            skip_frames = ((target_sec - frame_pts) * host_sample_rate.as_f64())
                .round()
                .max(0.0) as usize;
            skip_frames = skip_frames.min(total_stereo_frames);
            chunk_pts = target_sec;
        }
        if trim_before_sec.is_some() && skip_frames < total_stereo_frames {
            *trim_before_sec = None;
        }
    }

    if skip_frames >= total_stereo_frames {
        return;
    }

    let start_byte = skip_frames * 2 * std::mem::size_of::<f32>();
    let mut stereo_samples = Vec::with_capacity((total_stereo_frames - skip_frames) * 2);
    let (chunks, _) = valid[start_byte..].as_chunks::<4>();
    for &bytes in chunks {
        stereo_samples.push(f32::from_ne_bytes(bytes));
    }
    if !stereo_samples.is_empty() {
        // Keep consecutive chunks sample-contiguous; only re-anchor on real timestamp gaps.
        let raw_start = (chunk_pts * host_sample_rate.as_f64()).round() as i64;
        let tolerance = i64::from(host_sample_rate.as_u32() / 40);
        let start_sample = match *next_pts_samples {
            Some(expected) if (raw_start - expected).abs() <= tolerance => expected,
            _ => raw_start,
        };
        *next_pts_samples = Some(start_sample + (stereo_samples.len() / 2) as i64);
        out_vec.push(DecodedAudioChunk {
            pts_sec: chunk_pts,
            start_sample,
            stereo_samples,
        });
    }
}

fn extract_duration(
    input: &format::context::Input,
    stream_duration_ticks: i64,
    video_time_base: Rational,
) -> Option<Seconds> {
    let raw_dur = input.duration();
    if raw_dur > 0 && raw_dur != ffi::AV_NOPTS_VALUE {
        return Seconds::new(raw_dur as f64 / f64::from(ffi::AV_TIME_BASE));
    }
    if stream_duration_ticks > 0
        && stream_duration_ticks != ffi::AV_NOPTS_VALUE
        && video_time_base.denominator() > 0
    {
        return Seconds::new(ticks_to_seconds(stream_duration_ticks, video_time_base));
    }
    None
}

fn ticks_to_seconds(ticks: i64, time_base: Rational) -> f64 {
    if time_base.denominator() == 0 {
        return 0.0;
    }
    ticks as f64 * f64::from(time_base.numerator()) / f64::from(time_base.denominator())
}

fn is_eagain(err: &ffmpeg_next::Error) -> bool {
    matches!(
        err,
        ffmpeg_next::Error::Other { errno } if *errno == ffmpeg_next::error::EAGAIN
    )
}

fn is_eagain_or_eof(err: &ffmpeg_next::Error) -> bool {
    matches!(err, ffmpeg_next::Error::Eof) || is_eagain(err)
}

#[derive(Debug, Clone, Copy)]
struct HwBackendCandidate {
    device_type: ffi::AVHWDeviceType,
    pix_fmt: ffi::AVPixelFormat,
    name: &'static str,
}

fn hw_backend_candidates() -> &'static [HwBackendCandidate] {
    #[cfg(target_os = "windows")]
    {
        &[HwBackendCandidate {
            device_type: ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
            pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_D3D11,
            name: "d3d11va",
        }]
    }
    #[cfg(target_os = "macos")]
    {
        &[HwBackendCandidate {
            device_type: ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
            pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX,
            name: "videotoolbox",
        }]
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        &[
            HwBackendCandidate {
                device_type: ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_VAAPI,
                name: "vaapi",
            },
            HwBackendCandidate {
                device_type: ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_CUDA,
                name: "cuda",
            },
        ]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        &[]
    }
}

fn hw_pix_fmt_for_device(device_type: ffi::AVHWDeviceType) -> Option<ffi::AVPixelFormat> {
    match device_type {
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA => Some(ffi::AVPixelFormat::AV_PIX_FMT_D3D11),
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX => {
            Some(ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX)
        }
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI => Some(ffi::AVPixelFormat::AV_PIX_FMT_VAAPI),
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA => Some(ffi::AVPixelFormat::AV_PIX_FMT_CUDA),
        _ => None,
    }
}

fn codec_supports_hw_candidate(codec: ffmpeg_next::Codec, candidate: HwBackendCandidate) -> bool {
    let mut index = 0_i32;
    loop {
        // SAFETY: `codec.as_ptr()` is a static/valid `AVCodec` descriptor and `index >= 0`.
        let cfg = unsafe { ffi::avcodec_get_hw_config(codec.as_ptr(), index) };
        if cfg.is_null() {
            return false;
        }
        // SAFETY: `cfg` is non-null and points to a static `AVCodecHWConfig`.
        let cfg_ref = unsafe { &*cfg };
        let supports_device_ctx =
            (cfg_ref.methods & ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32) != 0;
        if supports_device_ctx
            && cfg_ref.device_type == candidate.device_type
            && cfg_ref.pix_fmt == candidate.pix_fmt
        {
            return true;
        }
        index += 1;
    }
}

fn is_sw_pix_fmt(fmt: ffi::AVPixelFormat) -> bool {
    // SAFETY: `av_pix_fmt_desc_get` accepts any `AVPixelFormat` enum value and returns either
    // null or a pointer to a static immutable `AVPixFmtDescriptor`.
    let desc = unsafe { ffi::av_pix_fmt_desc_get(fmt) };
    if desc.is_null() {
        return false;
    }
    // SAFETY: `desc` is non-null and points to a static `AVPixFmtDescriptor`.
    (unsafe { (*desc).flags } & (ffi::AV_PIX_FMT_FLAG_HWACCEL as u64)) == 0
}

/// # Safety
/// Called by FFmpeg inside `AVCodecContext` when negotiating decoder pixel formats.
/// `ctx` and `pix_fmts` must be valid pointers provided by libavcodec, with `pix_fmts`
/// terminated by `AV_PIX_FMT_NONE`.
unsafe extern "C" fn hw_get_format(
    ctx: *mut ffi::AVCodecContext,
    pix_fmts: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    let pick = std::panic::catch_unwind(|| {
        if pix_fmts.is_null() {
            return ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        }

        let desired_hw = if !ctx.is_null() {
            // SAFETY: Caller (`libavcodec`) guarantees `ctx` is valid for the callback duration.
            let hw_ref = unsafe { (*ctx).hw_device_ctx };
            if !hw_ref.is_null() {
                // SAFETY: `hw_ref` is a live `AVBufferRef` wrapping an `AVHWDeviceContext`.
                let hw_dev_data = unsafe { (*hw_ref).data as *const ffi::AVHWDeviceContext };
                if !hw_dev_data.is_null() {
                    // SAFETY: `hw_dev_data` points to the initialized `AVHWDeviceContext`.
                    let dev_type = unsafe { (*hw_dev_data).type_ };
                    hw_pix_fmt_for_device(dev_type)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let mut sw_fallback = None;
        let mut idx = 0_usize;
        loop {
            // SAFETY: `pix_fmts` is `AV_PIX_FMT_NONE`-terminated per FFmpeg's `get_format` contract.
            let fmt = unsafe { *pix_fmts.add(idx) };
            if fmt == ffi::AVPixelFormat::AV_PIX_FMT_NONE {
                break;
            }
            if desired_hw == Some(fmt) {
                return fmt;
            }
            if sw_fallback.is_none() && is_sw_pix_fmt(fmt) {
                sw_fallback = Some(fmt);
            }
            idx += 1;
        }

        sw_fallback.unwrap_or(ffi::AVPixelFormat::AV_PIX_FMT_NONE)
    });

    pick.unwrap_or(ffi::AVPixelFormat::AV_PIX_FMT_NONE)
}

fn canonical_codec_name(codec_id: codec::Id, found_codec: Option<ffmpeg_next::Codec>) -> String {
    if codec_id == codec::Id::AV1 {
        return "av1".to_owned();
    }
    found_codec
        .map(|c| c.name().to_string())
        .unwrap_or_else(|| format!("{codec_id:?}"))
}

fn select_hw_video_decoder(
    codec_id: codec::Id,
    found_codec: Option<ffmpeg_next::Codec>,
) -> Option<ffmpeg_next::Codec> {
    if codec_id == codec::Id::AV1 {
        // `avcodec_find_decoder(AV_CODEC_ID_AV1)` picks `libdav1d` first when enabled; explicitly
        // check FFmpeg's `av1` wrapper when probing HW backends so supported GPUs still get D3D11VA.
        return codec::decoder::find_by_name("av1").or(found_codec);
    }
    found_codec
}

fn select_software_video_decoder(
    codec_id: codec::Id,
    found_codec: Option<ffmpeg_next::Codec>,
) -> Option<ffmpeg_next::Codec> {
    if codec_id == codec::Id::AV1 {
        // FFmpeg's built-in `av1` decoder cannot decode in software (returns ENOSYS without HW).
        return codec::decoder::find_by_name("libdav1d")
            .or_else(|| codec::decoder::find_by_name("libaom-av1"))
            .or(found_codec);
    }
    found_codec
}

fn open_video_decoder(
    video_params: &codec::Parameters,
    found_codec: Option<ffmpeg_next::Codec>,
    video_time_base: Rational,
    allow_hw: bool,
) -> Result<(decoder::Video, Option<&'static str>), MediaError> {
    if allow_hw && let Some(codec) = select_hw_video_decoder(video_params.id(), found_codec) {
        for &candidate in hw_backend_candidates() {
            if !codec_supports_hw_candidate(codec, candidate) {
                continue;
            }
            let mut hw_ctx_ptr: *mut ffi::AVBufferRef = std::ptr::null_mut();
            // SAFETY: Output pointer is valid; null device/opts let FFmpeg pick the default GPU adapter.
            let ret = unsafe {
                ffi::av_hwdevice_ctx_create(
                    &mut hw_ctx_ptr,
                    candidate.device_type,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    0,
                )
            };
            if ret < 0 || hw_ctx_ptr.is_null() {
                continue;
            }

            let Ok(mut video_ctx) = codec::context::Context::from_parameters(video_params.clone())
            else {
                // SAFETY: `hw_ctx_ptr` was returned by `av_hwdevice_ctx_create` and is not attached yet.
                unsafe { ffi::av_buffer_unref(&mut hw_ctx_ptr) };
                continue;
            };
            video_ctx.set_time_base(video_time_base);

            let mut hw_threading = codec::threading::Config::count(1);
            hw_threading.kind = codec::threading::Type::Slice;
            video_ctx.set_threading(hw_threading);

            // SAFETY: `video_ctx.as_mut_ptr()` is an unopened `AVCodecContext` owned by `video_ctx`.
            // Transferring `hw_ctx_ptr` hands FFmpeg ownership so `avcodec_free_context` unrefs it.
            unsafe {
                let raw = video_ctx.as_mut_ptr();
                (*raw).hw_device_ctx = hw_ctx_ptr;
                (*raw).get_format = Some(hw_get_format);
                (*raw).extra_hw_frames = 8;
            }

            match video_ctx.decoder().open_as(codec) {
                Ok(opened) => {
                    let Ok(mut dec) = opened.video() else {
                        continue;
                    };
                    dec.set_packet_time_base(video_time_base);
                    return Ok((dec, Some(candidate.name)));
                }
                Err(err) => {
                    tracing::debug!(
                        error = %err,
                        hw_backend = candidate.name,
                        "failed to open HW video decoder; trying next candidate or SW fallback"
                    );
                }
            }
        }
    }

    let mut video_ctx =
        codec::context::Context::from_parameters(video_params.clone()).map_err(|source| {
            MediaError::UnsupportedOrCorruptStream {
                context: "video codec context",
                source,
            }
        })?;
    video_ctx.set_time_base(video_time_base);
    let decode_threads = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, 6));
    let mut video_threading = codec::threading::Config::count(decode_threads);
    video_threading.kind = codec::threading::Type::Frame;
    video_ctx.set_threading(video_threading);
    let sw_codec = select_software_video_decoder(video_params.id(), found_codec);
    let decoder_builder = video_ctx.decoder();
    let mut video_decoder = if let Some(codec) = sw_codec {
        decoder_builder.open_as(codec).and_then(|o| o.video())
    } else {
        decoder_builder.video()
    }
    .map_err(|source| MediaError::UnsupportedOrCorruptStream {
        context: "video decoder",
        source,
    })?;
    video_decoder.set_packet_time_base(video_time_base);
    Ok((video_decoder, None))
}

fn is_hw_video_frame(frame: &frame::Video) -> bool {
    // SAFETY: `frame` is a live initialized `AVFrame`.
    let raw = unsafe { frame.as_ptr() };
    // SAFETY: Reading `format` and `hw_frames_ctx` on the non-null `AVFrame` owned by `frame`.
    let (fmt, has_hw_ctx) = unsafe { ((*raw).format, !(*raw).hw_frames_ctx.is_null()) };
    has_hw_ctx
        || matches!(
            fmt,
            x if x == ffi::AVPixelFormat::AV_PIX_FMT_D3D11 as i32
                || x == ffi::AVPixelFormat::AV_PIX_FMT_D3D11VA_VLD as i32
                || x == ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as i32
                || x == ffi::AVPixelFormat::AV_PIX_FMT_VAAPI as i32
                || x == ffi::AVPixelFormat::AV_PIX_FMT_CUDA as i32
        )
}

fn unref_video_frame(frame: &mut frame::Video) {
    // SAFETY: `frame` holds a valid `AVFrame`; `av_frame_unref` resets references and releases any
    // backing GPU hardware surface back to its pool cleanly.
    unsafe { ffi::av_frame_unref(frame.as_mut_ptr()) };
}

fn transfer_hw_frame_to_cpu(
    hw_frame: &frame::Video,
    sw_staging: &mut frame::Video,
) -> Result<(), MediaError> {
    unref_video_frame(sw_staging);
    // SAFETY: Both `sw_staging` (cleared/unreffed) and `hw_frame` (live decoded HW frame) are valid
    // `AVFrame` pointers owned by `MediaDecoder` on the worker thread.
    let ret =
        unsafe { ffi::av_hwframe_transfer_data(sw_staging.as_mut_ptr(), hw_frame.as_ptr(), 0) };
    if ret < 0 {
        return Err(MediaError::DecodeFailed {
            context: "transferring HW video frame to CPU",
            source: ffmpeg_next::Error::from(ret),
        });
    }
    // Preserve `colorspace`, `color_range`, and timestamp metadata from the decoded HW frame.
    // SAFETY: Both `sw_staging` and `hw_frame` are valid initialized `AVFrame` structs.
    let _ = unsafe { ffi::av_frame_copy_props(sw_staging.as_mut_ptr(), hw_frame.as_ptr()) };
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn convert_cpu_video_frame(
    cpu_frame: &frame::Video,
    scaler: &mut Option<scaling::Context>,
    scaler_src: &mut Option<(Pixel, u32, u32)>,
    rgba_scratch: &mut frame::Video,
    scaled_size: &mut (u32, u32),
    viewport_hint: (u32, u32),
    max_gpu_texture_dim: u32,
    pts_sec: f64,
    video_recycle: &mut Vec<Vec<u8>>,
) -> Result<DecodedVideoBuffer, MediaError> {
    let src_fmt = cpu_frame.format();
    let src_w = cpu_frame.width();
    let src_h = cpu_frame.height();
    if src_fmt == Pixel::None || src_w == 0 || src_h == 0 {
        return Err(MediaError::ScalerInitFailed {
            source: ffmpeg_next::Error::InvalidData,
        });
    }

    if let Some(native) = pack_native_yuv_frame(
        cpu_frame,
        src_fmt,
        src_w,
        src_h,
        max_gpu_texture_dim,
        pts_sec,
        video_recycle,
    ) {
        return Ok(native);
    }

    let target_dst = compute_scaled_dimensions_bounded(
        src_w,
        src_h,
        viewport_hint.0,
        viewport_hint.1,
        max_gpu_texture_dim,
    );
    *scaled_size = target_dst;

    let needs_rebuild = scaler.is_none() || *scaler_src != Some((src_fmt, src_w, src_h));
    if needs_rebuild {
        let ctx = scaling::Context::get(
            src_fmt,
            src_w,
            src_h,
            Pixel::RGBA,
            target_dst.0,
            target_dst.1,
            scaling::Flags::FAST_BILINEAR,
        )
        .map_err(|source| MediaError::ScalerInitFailed { source })?;
        *scaler = Some(ctx);
        *scaler_src = Some((src_fmt, src_w, src_h));
        *rgba_scratch = frame::Video::empty();
    }

    if let Some(active_scaler) = scaler.as_mut() {
        match active_scaler.run(cpu_frame, rgba_scratch) {
            Ok(()) => {}
            Err(ffmpeg_next::Error::InputChanged) => {
                active_scaler.cached(
                    src_fmt,
                    src_w,
                    src_h,
                    Pixel::RGBA,
                    target_dst.0,
                    target_dst.1,
                    scaling::Flags::FAST_BILINEAR,
                );
                *scaler_src = Some((src_fmt, src_w, src_h));
                *rgba_scratch = frame::Video::empty();
                active_scaler
                    .run(cpu_frame, rgba_scratch)
                    .map_err(|source| MediaError::ScalerInitFailed { source })?;
            }
            Err(source) => return Err(MediaError::ScalerInitFailed { source }),
        }
    }

    let dst_w = rgba_scratch.width();
    let dst_h = rgba_scratch.height();
    let row_bytes = (dst_w as usize) * 4;
    let total_bytes = row_bytes * (dst_h as usize);
    let src_stride = rgba_scratch.stride(0);
    let src_data = rgba_scratch.data(0);

    let mut data = take_recycled_buffer(video_recycle, total_bytes);
    for y in 0..(dst_h as usize) {
        let src_start = y * src_stride;
        let dst_start = y * row_bytes;
        if src_start + row_bytes <= src_data.len() {
            data[dst_start..dst_start + row_bytes]
                .copy_from_slice(&src_data[src_start..src_start + row_bytes]);
        }
    }

    Ok(DecodedVideoBuffer {
        width: dst_w,
        height: dst_h,
        pts_sec,
        layout: VideoFrameLayout::rgba8(dst_w),
        data,
    })
}
