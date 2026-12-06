//! Preallocated 3-slot triple-buffered video frame exchange between worker and UI.

use triple_buffer::{Input, Output, TripleBuffer};
use video_player_sync::TimelineEpoch;

/// Maximum RGBA fallback frame width uploaded when scaling down oversized/exotic sources.
pub const MAX_VIEWPORT_WIDTH: u32 = 1920;
/// Maximum RGBA fallback frame height uploaded when scaling down oversized/exotic sources.
pub const MAX_VIEWPORT_HEIGHT: u32 = 1080;
/// Default maximum 2D GPU texture dimension before falling back to CPU `swscale`.
pub const DEFAULT_MAX_GPU_TEXTURE_DIM: u32 = 4096;
/// Minimum viewport dimension requested for scaling.
pub const MIN_VIEWPORT_DIM: u32 = 64;

/// Pixel buffer representation carried inside a [`DecodedFrame`] / [`DecodedVideoBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoPixelFormat {
    /// Tightly packed RGBA8 fallback (rare formats such as 4:2:2/4:4:4/alpha or >`max_texture_dim`).
    #[default]
    Rgba8,
    /// Semi-planar 8-bit 4:2:0 (`Y` plane `R8`, interleaved `UV` plane `Rg8`).
    Nv12,
    /// Tri-planar 8-bit 4:2:0 (`Y`, `U`, `V` planes, each `R8`).
    Yuv420p,
    /// Semi-planar 10-bit little-endian (top 10 bits of 16-bit word) 4:2:0 (`Y` 16-bit, `UV` 16-bit×2).
    P010,
}

/// YUV-to-RGB color matrix coefficients corresponding to FFmpeg `AVColorSpace`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoColorSpace {
    /// ITU-R BT.709 (HD/FHD standard).
    #[default]
    Bt709,
    /// ITU-R BT.601 / BT.470BG / SMPTE 170M (SD standard).
    Bt601,
    /// ITU-R BT.2020 NCL / CL (UHD / wide color gamut).
    Bt2020,
}

/// Sample value quantization range corresponding to FFmpeg `AVColorRange`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoColorRange {
    /// Studio / MPEG / TV limited range (`Y: 16..235`, `UV: 16..240` for 8-bit).
    #[default]
    Limited,
    /// PC / JPEG full range (`0..255` for 8-bit).
    Full,
}

/// Plane offsets, row strides, and color metadata describing a video buffer's memory layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoFrameLayout {
    /// Pixel format stored in the accompanying buffer.
    pub format: VideoPixelFormat,
    /// YUV-to-RGB color matrix (ignored for [`VideoPixelFormat::Rgba8`]).
    pub color_space: VideoColorSpace,
    /// Sample quantization range (ignored for [`VideoPixelFormat::Rgba8`]).
    pub color_range: VideoColorRange,
    /// Byte offsets into the backing `Vec<u8>` for up to 3 planes (`[Y/RGBA, U/UV, V]`).
    pub plane_offsets: [usize; 3],
    /// Row stride in bytes for each active plane (`0` for unused planes).
    pub plane_strides: [u32; 3],
}

impl VideoFrameLayout {
    /// Tightly packed RGBA8 layout for `width`-pixel rows.
    #[must_use]
    pub fn rgba8(width: u32) -> Self {
        Self {
            format: VideoPixelFormat::Rgba8,
            color_space: VideoColorSpace::Bt709,
            color_range: VideoColorRange::Full,
            plane_offsets: [0, 0, 0],
            plane_strides: [width.saturating_mul(4), 0, 0],
        }
    }

    /// Tightly packed semi-planar 8-bit NV12 layout for `width x height`.
    #[must_use]
    pub fn nv12(
        width: u32,
        height: u32,
        color_space: VideoColorSpace,
        color_range: VideoColorRange,
    ) -> Self {
        let y_stride = width;
        let y_bytes = (y_stride as usize).saturating_mul(height as usize);
        let uv_w = width.div_ceil(2);
        let uv_stride = uv_w.saturating_mul(2);
        Self {
            format: VideoPixelFormat::Nv12,
            color_space,
            color_range,
            plane_offsets: [0, y_bytes, 0],
            plane_strides: [y_stride, uv_stride, 0],
        }
    }

    /// Tightly packed tri-planar 8-bit YUV420P layout for `width x height`.
    #[must_use]
    pub fn yuv420p(
        width: u32,
        height: u32,
        color_space: VideoColorSpace,
        color_range: VideoColorRange,
    ) -> Self {
        let y_stride = width;
        let y_bytes = (y_stride as usize).saturating_mul(height as usize);
        let uv_w = width.div_ceil(2);
        let uv_h = height.div_ceil(2);
        let uv_bytes = (uv_w as usize).saturating_mul(uv_h as usize);
        Self {
            format: VideoPixelFormat::Yuv420p,
            color_space,
            color_range,
            plane_offsets: [0, y_bytes, y_bytes.saturating_add(uv_bytes)],
            plane_strides: [y_stride, uv_w, uv_w],
        }
    }

    /// Tightly packed semi-planar 10-bit P010LE layout for `width x height`.
    #[must_use]
    pub fn p010(
        width: u32,
        height: u32,
        color_space: VideoColorSpace,
        color_range: VideoColorRange,
    ) -> Self {
        let y_stride = width.saturating_mul(2);
        let y_bytes = (y_stride as usize).saturating_mul(height as usize);
        let uv_w = width.div_ceil(2);
        let uv_stride = uv_w.saturating_mul(4);
        Self {
            format: VideoPixelFormat::P010,
            color_space,
            color_range,
            plane_offsets: [0, y_bytes, 0],
            plane_strides: [y_stride, uv_stride, 0],
        }
    }

    /// Returns the number of active planes (`1` for RGBA8, `2` for NV12/P010, `3` for YUV420P).
    #[must_use]
    pub const fn plane_count(&self) -> usize {
        match self.format {
            VideoPixelFormat::Rgba8 => 1,
            VideoPixelFormat::Nv12 | VideoPixelFormat::P010 => 2,
            VideoPixelFormat::Yuv420p => 3,
        }
    }

    /// Returns `(plane_width_texels, plane_height_rows, min_row_bytes)` for `plane_idx`.
    #[must_use]
    pub fn plane_dimensions(
        &self,
        width: u32,
        height: u32,
        plane_idx: usize,
    ) -> Option<(u32, u32, usize)> {
        if width == 0 || height == 0 {
            return None;
        }
        let chroma_w = width.div_ceil(2);
        let chroma_h = height.div_ceil(2);
        match (self.format, plane_idx) {
            (VideoPixelFormat::Rgba8, 0) => Some((width, height, (width as usize).checked_mul(4)?)),
            (VideoPixelFormat::Nv12, 0) => Some((width, height, width as usize)),
            (VideoPixelFormat::Nv12, 1) => {
                Some((chroma_w, chroma_h, (chroma_w as usize).checked_mul(2)?))
            }
            (VideoPixelFormat::Yuv420p, 0) => Some((width, height, width as usize)),
            (VideoPixelFormat::Yuv420p, 1 | 2) => Some((chroma_w, chroma_h, chroma_w as usize)),
            (VideoPixelFormat::P010, 0) => Some((width, height, (width as usize).checked_mul(2)?)),
            (VideoPixelFormat::P010, 1) => {
                Some((chroma_w, chroma_h, (chroma_w as usize).checked_mul(4)?))
            }
            _ => None,
        }
    }

    /// Computes the minimum backing buffer size needed to store all active planes cleanly.
    #[must_use]
    pub fn required_buffer_bytes(&self, width: u32, height: u32) -> Option<usize> {
        let mut max_end = 0_usize;
        for idx in 0..self.plane_count() {
            let (_, rows, min_row_bytes) = self.plane_dimensions(width, height, idx)?;
            let stride = self.plane_strides[idx] as usize;
            if stride < min_row_bytes {
                return None;
            }
            let plane_bytes = stride.checked_mul(rows as usize)?;
            let end = self.plane_offsets[idx].checked_add(plane_bytes)?;
            max_end = max_end.max(end);
        }
        Some(max_end)
    }
}

/// Decoded video frame stored inside a reusable triple-buffer slot.
#[derive(Debug, Clone, Default)]
pub struct DecodedFrame {
    /// Visible frame width in pixels (`0` when empty/cleared).
    pub width: u32,
    /// Visible frame height in pixels (`0` when empty/cleared).
    pub height: u32,
    /// Presentation timestamp in seconds.
    pub pts_sec: f64,
    /// Timeline epoch active when this frame was produced.
    pub epoch: TimelineEpoch,
    /// Monotonically increasing frame counter for UI texture deduplication.
    pub generation: u64,
    /// Pixel format, plane offsets/strides, and color metadata.
    pub layout: VideoFrameLayout,
    /// Pixel data holding planar YUV or fallback RGBA8 bytes.
    pub data: Vec<u8>,
}

impl DecodedFrame {
    /// Validates that `self.data` safely covers all planes described by `self.layout`.
    #[must_use]
    pub fn has_valid_data(&self) -> bool {
        self.layout
            .required_buffer_bytes(self.width, self.height)
            .is_some_and(|needed| self.data.len() >= needed)
    }

    /// Returns the slice for `plane_idx` (length `stride * rows`), or `None` if out of bounds.
    #[must_use]
    pub fn plane_slice(&self, plane_idx: usize) -> Option<&[u8]> {
        let (_, rows, min_row_bytes) =
            self.layout
                .plane_dimensions(self.width, self.height, plane_idx)?;
        let stride = self.layout.plane_strides[plane_idx] as usize;
        if stride < min_row_bytes {
            return None;
        }
        let offset = self.layout.plane_offsets[plane_idx];
        let len = stride.checked_mul(rows as usize)?;
        let end = offset.checked_add(len)?;
        self.data.get(offset..end)
    }
}

/// Producer end owned exclusively by the background media worker thread.
pub struct FramePublisher {
    input: Input<DecodedFrame>,
    next_generation: u64,
}

impl FramePublisher {
    /// Writes a new RGBA8 frame directly into the triple buffer's back slot, reusing
    /// existing `Vec<u8>` capacity whenever possible, then publishes atomically.
    pub fn write_frame<F>(
        &mut self,
        width: u32,
        height: u32,
        pts_sec: f64,
        epoch: TimelineEpoch,
        fill: F,
    ) where
        F: FnOnce(&mut [u8]),
    {
        let byte_len = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        let slot = self.input.input_buffer_mut();
        slot.width = width;
        slot.height = height;
        slot.pts_sec = pts_sec;
        slot.epoch = epoch;
        slot.layout = VideoFrameLayout::rgba8(width);
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        slot.generation = self.next_generation;
        if slot.data.capacity() > byte_len.saturating_mul(2) {
            slot.data.clear();
            slot.data.shrink_to(byte_len);
        }
        slot.data.resize(byte_len, 0);
        fill(&mut slot.data[..byte_len]);
        self.input.publish();
    }

    /// Swaps a tightly packed RGBA8 buffer directly into the triple buffer's back slot in O(1).
    pub fn swap_frame(
        &mut self,
        width: u32,
        height: u32,
        pts_sec: f64,
        epoch: TimelineEpoch,
        rgba: &mut Vec<u8>,
    ) {
        self.swap_video_frame(
            width,
            height,
            pts_sec,
            epoch,
            VideoFrameLayout::rgba8(width),
            rgba,
        );
    }

    /// Swaps any planar YUV or fallback RGBA8 buffer directly into the triple buffer's back slot
    /// in O(1), returning the slot's previous buffer via `data` for recycling without copying.
    pub fn swap_video_frame(
        &mut self,
        width: u32,
        height: u32,
        pts_sec: f64,
        epoch: TimelineEpoch,
        layout: VideoFrameLayout,
        data: &mut Vec<u8>,
    ) {
        let slot = self.input.input_buffer_mut();
        slot.width = width;
        slot.height = height;
        slot.pts_sec = pts_sec;
        slot.epoch = epoch;
        slot.layout = layout;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        slot.generation = self.next_generation;
        std::mem::swap(&mut slot.data, data);
        self.input.publish();
    }

    /// Publishes an empty frame clearing the viewport (for example, on unload or pre-roll).
    pub fn clear(&mut self, epoch: TimelineEpoch) {
        let slot = self.input.input_buffer_mut();
        slot.width = 0;
        slot.height = 0;
        slot.pts_sec = 0.0;
        slot.epoch = epoch;
        slot.layout = VideoFrameLayout::default();
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        slot.generation = self.next_generation;
        slot.data = Vec::new();
        self.input.publish();
    }

    /// Clears and releases backing buffers across the triple-buffer slots immediately.
    pub fn clear_and_release(&mut self, epoch: TimelineEpoch) {
        self.clear(epoch);
        self.clear(epoch);
    }
}

/// Consumer end owned by the GUI thread.
pub struct FrameReceiver {
    output: Output<DecodedFrame>,
}

impl FrameReceiver {
    /// Polls for a newly published frame, returning `Some(&DecodedFrame)` only when new data arrived.
    pub fn poll_latest(&mut self) -> Option<&DecodedFrame> {
        if self.output.update() {
            Some(self.output.output_buffer())
        } else {
            None
        }
    }

    /// Returns a reference to the currently visible output slot without polling.
    pub fn current(&self) -> &DecodedFrame {
        self.output.output_buffer()
    }
}

/// Creates a lock-free 3-slot triple-buffered channel for video frames.
pub fn create_frame_channel() -> (FramePublisher, FrameReceiver) {
    let (input, output) = TripleBuffer::new(&DecodedFrame::default()).split();
    (
        FramePublisher {
            input,
            next_generation: 0,
        },
        FrameReceiver { output },
    )
}

/// Computes aspect-preserving, bounded even dimensions for CPU `swscale` fallback.
///
/// Never upscales above `src_w x src_h`, clamps within `[2..=max_w]` by `[2..=max_h]`,
/// and rounds down to even numbers for SIMD friendliness.
pub fn compute_scaled_dimensions_bounded(
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
    max_dim: u32,
) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (2, 2);
    }

    let safe_max_w = MAX_VIEWPORT_WIDTH.min(max_dim.max(2));
    let safe_max_h = MAX_VIEWPORT_HEIGHT.min(max_dim.max(2));
    let min_dim = MIN_VIEWPORT_DIM.min(safe_max_w).min(safe_max_h);

    let bound_w = target_w.clamp(min_dim, safe_max_w).min(src_w.max(2));
    let bound_h = target_h.clamp(min_dim, safe_max_h).min(src_h.max(2));

    let scale_x = f64::from(bound_w) / f64::from(src_w);
    let scale_y = f64::from(bound_h) / f64::from(src_h);
    let scale = scale_x.min(scale_y).min(1.0);

    let raw_w = (f64::from(src_w) * scale).floor() as u32;
    let raw_h = (f64::from(src_h) * scale).floor() as u32;

    let dst_w = (raw_w & !1).clamp(2, safe_max_w);
    let dst_h = (raw_h & !1).clamp(2, safe_max_h);
    (dst_w, dst_h)
}

/// Computes aspect-preserving, viewport-bounded even dimensions for `swscale` fallback.
pub fn compute_scaled_dimensions(
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
) -> (u32, u32) {
    compute_scaled_dimensions_bounded(
        src_w,
        src_h,
        target_w,
        target_h,
        DEFAULT_MAX_GPU_TEXTURE_DIM,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_dimensions_preserve_aspect_and_bounds() {
        assert_eq!(compute_scaled_dimensions(320, 240, 160, 120), (160, 120));
        assert_eq!(
            compute_scaled_dimensions(3840, 2160, 4000, 3000),
            (1920, 1080)
        );
        // Never upscales above source dimensions.
        assert_eq!(compute_scaled_dimensions(320, 240, 1920, 1080), (320, 240));
        // Rounds to even dimensions.
        let (w, h) = compute_scaled_dimensions(1920, 1080, 720, 460);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        assert!(w <= 720 && h <= 460);
    }

    #[test]
    fn swap_frame_transfers_pixels_zero_copy_and_increments_generation() {
        let (mut tx, mut rx) = create_frame_channel();
        let mut buf = vec![0xAA_u8; 4 * 2 * 4];
        let src_ptr = buf.as_ptr();

        tx.swap_frame(4, 2, 1.25, TimelineEpoch::INITIAL, &mut buf);
        assert!(buf.is_empty());

        let frame = rx.poll_latest().expect("published swapped frame");
        assert_eq!(frame.width, 4);
        assert_eq!(frame.height, 2);
        assert_eq!(frame.layout.format, VideoPixelFormat::Rgba8);
        assert!((frame.pts_sec - 1.25).abs() < 1e-12);
        assert_eq!(frame.generation, 1);
        assert_eq!(frame.data.as_ptr(), src_ptr);
        assert!(frame.has_valid_data());
        assert!(frame.data.iter().all(|&b| b == 0xAA));
    }

    #[test]
    fn planar_layouts_compute_exact_odd_and_even_plane_slices() {
        let nv12 = VideoFrameLayout::nv12(5, 3, VideoColorSpace::Bt709, VideoColorRange::Limited);
        assert_eq!(nv12.plane_count(), 2);
        assert_eq!(nv12.plane_dimensions(5, 3, 0), Some((5, 3, 5)));
        assert_eq!(nv12.plane_dimensions(5, 3, 1), Some((3, 2, 6)));
        assert_eq!(nv12.required_buffer_bytes(5, 3), Some(15 + 12));

        let yuv420 = VideoFrameLayout::yuv420p(5, 3, VideoColorSpace::Bt601, VideoColorRange::Full);
        assert_eq!(yuv420.plane_count(), 3);
        assert_eq!(yuv420.required_buffer_bytes(5, 3), Some(15 + 6 + 6));

        let p010 = VideoFrameLayout::p010(5, 3, VideoColorSpace::Bt2020, VideoColorRange::Limited);
        assert_eq!(p010.plane_count(), 2);
        assert_eq!(p010.plane_dimensions(5, 3, 0), Some((5, 3, 10)));
        assert_eq!(p010.plane_dimensions(5, 3, 1), Some((3, 2, 12)));
        assert_eq!(p010.required_buffer_bytes(5, 3), Some(30 + 24));
    }
}
