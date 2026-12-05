//! FFmpeg demuxer, video/audio decoders, `swscale` RGBA scaler, and `swresample` stereo resampler.

use crate::error::MediaError;
use crate::frame_pool::{FramePublisher, compute_scaled_dimensions};
use crate::runtime_loader::ensure_ffmpeg_loaded;
use ffmpeg_next::format::{Pixel, Sample};
use ffmpeg_next::media::Type;
use ffmpeg_next::software::{resampling, scaling};
use ffmpeg_next::util::format::sample::Type as SampleType;
use ffmpeg_next::{ChannelLayout, Packet, Rational, codec, decoder, ffi, format, frame};
use std::path::{Path, PathBuf};
use video_player_sync::{SampleRate, Seconds, TimelineEpoch};

const RECYCLABLE_BUFFER_POOL_LIMIT: usize = 2;
const SCALER_HYSTERESIS_PX: i32 = 4;
const PACKETS_PER_BATCH: usize = 4;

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

/// Decoded and scaled RGBA8 video frame staged for timed presentation.
#[derive(Debug, Clone)]
pub struct DecodedVideoBuffer {
    /// Scaled frame width in pixels.
    pub width: u32,
    /// Scaled frame height in pixels.
    pub height: u32,
    /// Presentation timestamp in seconds.
    pub pts_sec: f64,
    /// Tightly packed RGBA8 bytes (`width * height * 4`).
    pub rgba: Vec<u8>,
}

/// Decoded and resampled stereo `f32` audio chunk staged with its starting PTS.
#[derive(Debug, Clone)]
pub struct DecodedAudioChunk {
    /// Timestamp of the first stereo frame in seconds.
    pub pts_sec: f64,
    /// Interleaved stereo `f32` samples (`[L0, R0, L1, R1, ...]`) at host sample rate.
    pub stereo_samples: Vec<f32>,
}

struct AudioStreamState {
    stream_index: usize,
    time_base: Rational,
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
    video_decoded_frame: frame::Video,
    rgba_scratch: frame::Video,
    scaler: Option<scaling::Context>,
    scaler_src: Option<(Pixel, u32, u32)>,
    scaled_size: (u32, u32),
    viewport_hint: (u32, u32),
    host_sample_rate: SampleRate,
    audio: Option<AudioStreamState>,
    audio_trim_before_sec: Option<f64>,
    sent_eof: bool,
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
        let video_codec = codec::decoder::find(video_params.id())
            .map(|c| c.name().to_string())
            .unwrap_or_else(|| format!("{:?}", video_params.id()));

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
        let mut video_ctx =
            codec::context::Context::from_parameters(video_params).map_err(|source| {
                MediaError::UnsupportedOrCorruptStream {
                    context: "video codec context",
                    source,
                }
            })?;
        video_ctx.set_time_base(video_time_base);
        let mut video_threading = codec::threading::Config::count(2);
        video_threading.kind = codec::threading::Type::Frame;
        video_ctx.set_threading(video_threading);
        let mut video_decoder = video_ctx.decoder().video().map_err(|source| {
            MediaError::UnsupportedOrCorruptStream {
                context: "video decoder",
                source,
            }
        })?;
        video_decoder.set_packet_time_base(video_time_base);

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
            Some(AudioStreamState {
                stream_index: audio_stream_index,
                time_base: audio_time_base,
                decoder: audio_decoder,
                resampler: None,
                decoded_frame: frame::Audio::empty(),
                flushed_resampler: false,
            })
        } else {
            None
        };

        let scaled_size =
            compute_scaled_dimensions(width, height, target_viewport.0, target_viewport.1);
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

        Ok(Self {
            input,
            metadata,
            video_stream_index,
            video_time_base,
            video_decoder,
            video_decoded_frame: frame::Video::empty(),
            rgba_scratch: frame::Video::empty(),
            scaler: None,
            scaler_src: None,
            scaled_size,
            viewport_hint: target_viewport,
            host_sample_rate,
            audio,
            audio_trim_before_sec: None,
            sent_eof: false,
            reached_eof: false,
        })
    }

    /// Returns metadata for the opened media file.
    pub fn metadata(&self) -> &MediaMetadata {
        &self.metadata
    }

    /// Returns `true` if all streams have finished draining after container EOF.
    pub fn is_eof(&self) -> bool {
        self.reached_eof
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

    /// Updates the target UI viewport size; invalidates `swscale` only past a 4 px hysteresis.
    pub fn set_viewport_hint(&mut self, width: u32, height: u32) {
        self.viewport_hint = (width, height);
        let next_scaled =
            compute_scaled_dimensions(self.metadata.width, self.metadata.height, width, height);
        let dw = (next_scaled.0 as i32 - self.scaled_size.0 as i32).abs();
        let dh = (next_scaled.1 as i32 - self.scaled_size.1 as i32).abs();
        if dw > SCALER_HYSTERESIS_PX || dh > SCALER_HYSTERESIS_PX {
            self.scaled_size = next_scaled;
            self.scaler = None;
        }
    }

    /// Seeks the container to the nearest keyframe at or before `target` and flushes decoders.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::SeekFailed`] if FFmpeg refuses to seek the stream.
    pub fn seek(&mut self, target: Seconds) -> Result<(), MediaError> {
        let ts_us = (target.as_f64() * f64::from(ffi::AV_TIME_BASE)).round() as i64;
        if let Err(primary_err) = self.input.seek(ts_us, ..ts_us.saturating_add(1)) {
            self.input
                .seek(ts_us, ..)
                .map_err(|_| MediaError::SeekFailed {
                    target_sec: target.as_f64(),
                    source: primary_err,
                })?;
        }

        self.video_decoder.flush();
        if let Some(audio) = &mut self.audio {
            audio.decoder.flush();
            audio.resampler = None;
            audio.flushed_resampler = false;
        }
        self.audio_trim_before_sec = Some(target.as_f64());
        self.sent_eof = false;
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
        self.seek(target)?;
        audio_out.clear();

        let target_sec = target.as_f64();
        let half_frame_sec = if self.metadata.fps > 1.0 {
            0.5 / self.metadata.fps
        } else {
            0.015
        };

        let mut best_video: Option<DecodedVideoBuffer> = None;
        let mut staging_video = Vec::new();
        let mut staging_audio = Vec::new();

        loop {
            staging_video.clear();
            staging_audio.clear();

            let more = self.decode_next_batch_internal(
                &mut staging_video,
                video_recycle,
                if collect_audio {
                    Some(&mut staging_audio)
                } else {
                    None
                },
            )?;

            if collect_audio {
                audio_out.append(&mut staging_audio);
            }

            let mut landed = false;
            for frame in staging_video.drain(..) {
                if landed {
                    recycle_buffer(video_recycle, frame.rgba);
                    continue;
                }
                let pts = frame.pts_sec;
                if let Some(prev) = best_video.replace(frame) {
                    recycle_buffer(video_recycle, prev.rgba);
                }
                if pts + half_frame_sec >= target_sec {
                    landed = true;
                }
            }

            if landed || !more {
                break;
            }
        }

        if let Some(frame) = best_video {
            let pts_sec = frame.pts_sec;
            frame_pub.write_frame(frame.width, frame.height, pts_sec, epoch, |dst| {
                dst.copy_from_slice(&frame.rgba);
            });
            recycle_buffer(video_recycle, frame.rgba);
            Ok(Some(pts_sec))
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
        self.decode_next_batch_internal(video_out, video_recycle, Some(audio_out))
    }

    fn decode_next_batch_internal(
        &mut self,
        video_out: &mut Vec<DecodedVideoBuffer>,
        video_recycle: &mut Vec<Vec<u8>>,
        mut audio_out: Option<&mut Vec<DecodedAudioChunk>>,
    ) -> Result<bool, MediaError> {
        if self.reached_eof {
            return Ok(false);
        }

        let mut packet = Packet::empty();
        let initial_v = video_out.len();
        let initial_a = audio_out.as_ref().map_or(0, |a| a.len());

        for _ in 0..PACKETS_PER_BATCH {
            if !self.sent_eof {
                match packet.read(&mut self.input) {
                    Ok(()) => {
                        let stream_idx = packet.stream();
                        if stream_idx == self.video_stream_index {
                            self.send_video_packet(&packet)?;
                            self.drain_video_frames(video_out, video_recycle)?;
                        } else if self
                            .audio
                            .as_ref()
                            .is_some_and(|a| a.stream_index == stream_idx)
                        {
                            self.send_audio_packet(&packet)?;
                            self.drain_audio_frames(audio_out.as_deref_mut())?;
                        }
                    }
                    Err(ffmpeg_next::Error::Eof) => {
                        self.sent_eof = true;
                        let _ = self.video_decoder.send_eof();
                        self.drain_video_frames(video_out, video_recycle)?;
                        if let Some(audio) = &mut self.audio {
                            let _ = audio.decoder.send_eof();
                        }
                        self.drain_audio_frames(audio_out.as_deref_mut())?;
                        self.flush_audio_resampler(audio_out.as_deref_mut())?;
                        self.reached_eof = true;
                        return Ok(false);
                    }
                    Err(err) => {
                        return Err(MediaError::DecodeFailed {
                            context: "reading packet",
                            source: err,
                        });
                    }
                }
            }

            let produced_anything = video_out.len() > initial_v
                || audio_out.as_ref().is_some_and(|a| a.len() > initial_a);
            if produced_anything {
                return Ok(true);
            }
        }

        Ok(!self.reached_eof)
    }

    fn send_video_packet(&mut self, packet: &Packet) -> Result<(), MediaError> {
        match self.video_decoder.send_packet(packet) {
            Ok(()) => Ok(()),
            Err(err) if is_eagain(&err) => Ok(()),
            Err(source) => Err(MediaError::DecodeFailed {
                context: "sending video packet",
                source,
            }),
        }
    }

    fn send_audio_packet(&mut self, packet: &Packet) -> Result<(), MediaError> {
        let Some(audio) = &mut self.audio else {
            return Ok(());
        };
        match audio.decoder.send_packet(packet) {
            Ok(()) => Ok(()),
            Err(err) if is_eagain(&err) => Ok(()),
            Err(source) => Err(MediaError::DecodeFailed {
                context: "sending audio packet",
                source,
            }),
        }
    }

    fn drain_video_frames(
        &mut self,
        video_out: &mut Vec<DecodedVideoBuffer>,
        video_recycle: &mut Vec<Vec<u8>>,
    ) -> Result<(), MediaError> {
        loop {
            match self
                .video_decoder
                .receive_frame(&mut self.video_decoded_frame)
            {
                Ok(()) => {
                    let frame_pts = self
                        .video_decoded_frame
                        .timestamp()
                        .or_else(|| self.video_decoded_frame.pts())
                        .map_or(0.0, |ts| ticks_to_seconds(ts, self.video_time_base))
                        .max(0.0);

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
        let src_fmt = self.video_decoded_frame.format();
        let src_w = self.video_decoded_frame.width();
        let src_h = self.video_decoded_frame.height();
        if src_fmt == Pixel::None || src_w == 0 || src_h == 0 {
            return Err(MediaError::ScalerInitFailed {
                source: ffmpeg_next::Error::InvalidData,
            });
        }

        let target_dst =
            compute_scaled_dimensions(src_w, src_h, self.viewport_hint.0, self.viewport_hint.1);
        self.scaled_size = target_dst;

        let needs_rebuild =
            self.scaler.is_none() || self.scaler_src != Some((src_fmt, src_w, src_h));
        if needs_rebuild {
            let ctx = scaling::Context::get(
                src_fmt,
                src_w,
                src_h,
                Pixel::RGBA,
                target_dst.0,
                target_dst.1,
                scaling::Flags::BILINEAR,
            )
            .map_err(|source| MediaError::ScalerInitFailed { source })?;
            self.scaler = Some(ctx);
            self.scaler_src = Some((src_fmt, src_w, src_h));
            self.rgba_scratch = frame::Video::empty();
        }

        if let Some(scaler) = &mut self.scaler {
            match scaler.run(&self.video_decoded_frame, &mut self.rgba_scratch) {
                Ok(()) => {}
                Err(ffmpeg_next::Error::InputChanged) => {
                    scaler.cached(
                        src_fmt,
                        src_w,
                        src_h,
                        Pixel::RGBA,
                        target_dst.0,
                        target_dst.1,
                        scaling::Flags::BILINEAR,
                    );
                    self.scaler_src = Some((src_fmt, src_w, src_h));
                    self.rgba_scratch = frame::Video::empty();
                    scaler
                        .run(&self.video_decoded_frame, &mut self.rgba_scratch)
                        .map_err(|source| MediaError::ScalerInitFailed { source })?;
                }
                Err(source) => return Err(MediaError::ScalerInitFailed { source }),
            }
        }

        let dst_w = self.rgba_scratch.width();
        let dst_h = self.rgba_scratch.height();
        let row_bytes = (dst_w as usize) * 4;
        let total_bytes = row_bytes * (dst_h as usize);
        let src_stride = self.rgba_scratch.stride(0);
        let src_data = self.rgba_scratch.data(0);

        let mut rgba = video_recycle.pop().unwrap_or_default();
        if rgba.capacity() > total_bytes.saturating_mul(2) {
            rgba.clear();
            rgba.shrink_to(total_bytes);
        }
        rgba.resize(total_bytes, 0);

        for y in 0..(dst_h as usize) {
            let src_start = y * src_stride;
            let dst_start = y * row_bytes;
            if src_start + row_bytes <= src_data.len() {
                rgba[dst_start..dst_start + row_bytes]
                    .copy_from_slice(&src_data[src_start..src_start + row_bytes]);
            }
        }

        Ok(DecodedVideoBuffer {
            width: dst_w,
            height: dst_h,
            pts_sec,
            rgba,
        })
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
                        .max(0.0);

                    let src_fmt = audio.decoded_frame.format();
                    if src_fmt == Sample::None {
                        continue;
                    }
                    let src_rate = if audio.decoded_frame.rate() > 0 {
                        audio.decoded_frame.rate()
                    } else {
                        audio.decoder.rate()
                    };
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
                        frame_pts,
                        self.host_sample_rate,
                        &mut self.audio_trim_before_sec,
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
            let tail_pts = self.metadata.duration.map_or(0.0, Seconds::as_f64);
            push_resampled_audio_frame(
                &flush_frame,
                tail_pts,
                self.host_sample_rate,
                &mut self.audio_trim_before_sec,
                out_vec,
            );
            flush_frame =
                frame::Audio::new(Sample::F32(SampleType::Packed), 2048, ChannelLayout::STEREO);
        }
        if flush_frame.samples() > 0 {
            let tail_pts = self.metadata.duration.map_or(0.0, Seconds::as_f64);
            push_resampled_audio_frame(
                &flush_frame,
                tail_pts,
                self.host_sample_rate,
                &mut self.audio_trim_before_sec,
                out_vec,
            );
        }
        Ok(())
    }
}

/// Returns an unused RGBA buffer back to the caller's pool up to the cap.
pub fn recycle_buffer(pool: &mut Vec<Vec<u8>>, mut buf: Vec<u8>) {
    if pool.len() < RECYCLABLE_BUFFER_POOL_LIMIT {
        buf.clear();
        pool.push(buf);
    }
}

fn push_resampled_audio_frame(
    out_frame: &frame::Audio,
    frame_pts: f64,
    host_sample_rate: SampleRate,
    trim_before_sec: &mut Option<f64>,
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

    if let Some(target_sec) = *trim_before_sec {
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
        if skip_frames < total_stereo_frames {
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
        out_vec.push(DecodedAudioChunk {
            pts_sec: chunk_pts,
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
