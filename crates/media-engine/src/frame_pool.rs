//! Preallocated 3-slot triple-buffered RGBA8 frame exchange between worker and UI.

use triple_buffer::{Input, Output, TripleBuffer};
use video_player_sync::TimelineEpoch;

/// Maximum RGBA frame width uploaded in v1 (`1920x1080`).
pub const MAX_VIEWPORT_WIDTH: u32 = 1920;
/// Maximum RGBA frame height uploaded in v1 (`1920x1080`).
pub const MAX_VIEWPORT_HEIGHT: u32 = 1080;
/// Minimum viewport dimension requested for scaling.
pub const MIN_VIEWPORT_DIM: u32 = 64;

/// Decoded RGBA8 video frame stored inside a reusable triple-buffer slot.
#[derive(Debug, Clone, Default)]
pub struct DecodedFrame {
    /// Scaled frame width in pixels (`0` when empty/cleared).
    pub width: u32,
    /// Scaled frame height in pixels (`0` when empty/cleared).
    pub height: u32,
    /// Presentation timestamp in seconds.
    pub pts_sec: f64,
    /// Timeline epoch active when this frame was produced.
    pub epoch: TimelineEpoch,
    /// Monotonically increasing frame counter for UI texture deduplication.
    pub generation: u64,
    /// Tightly packed RGBA8 pixel data (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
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
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        slot.generation = self.next_generation;
        if slot.rgba.capacity() > byte_len.saturating_mul(2) {
            slot.rgba.clear();
            slot.rgba.shrink_to(byte_len);
        }
        slot.rgba.resize(byte_len, 0);
        fill(&mut slot.rgba[..byte_len]);
        self.input.publish();
    }

    /// Swaps a tightly packed RGBA8 buffer directly into the triple buffer's back slot in O(1),
    /// returning the slot's previous buffer via `rgba` for recycling without copying pixels.
    pub fn swap_frame(
        &mut self,
        width: u32,
        height: u32,
        pts_sec: f64,
        epoch: TimelineEpoch,
        rgba: &mut Vec<u8>,
    ) {
        let slot = self.input.input_buffer_mut();
        slot.width = width;
        slot.height = height;
        slot.pts_sec = pts_sec;
        slot.epoch = epoch;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        slot.generation = self.next_generation;
        std::mem::swap(&mut slot.rgba, rgba);
        self.input.publish();
    }

    /// Publishes an empty frame clearing the viewport (for example, on unload or pre-roll).
    pub fn clear(&mut self, epoch: TimelineEpoch) {
        let slot = self.input.input_buffer_mut();
        slot.width = 0;
        slot.height = 0;
        slot.pts_sec = 0.0;
        slot.epoch = epoch;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        slot.generation = self.next_generation;
        slot.rgba = Vec::new();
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

/// Creates a lock-free 3-slot triple-buffered channel for RGBA8 video frames.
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

/// Computes aspect-preserving, viewport-bounded even dimensions for `swscale`.
///
/// Never upscales above `src_w x src_h`, clamps within `[2..=MAX_VIEWPORT_WIDTH]` by
/// `[2..=MAX_VIEWPORT_HEIGHT]`, and rounds down to even numbers for SIMD friendliness.
pub fn compute_scaled_dimensions(
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (2, 2);
    }

    let bound_w = target_w
        .clamp(MIN_VIEWPORT_DIM, MAX_VIEWPORT_WIDTH)
        .min(src_w.max(2));
    let bound_h = target_h
        .clamp(MIN_VIEWPORT_DIM, MAX_VIEWPORT_HEIGHT)
        .min(src_h.max(2));

    let scale_x = f64::from(bound_w) / f64::from(src_w);
    let scale_y = f64::from(bound_h) / f64::from(src_h);
    let scale = scale_x.min(scale_y).min(1.0);

    let raw_w = (f64::from(src_w) * scale).floor() as u32;
    let raw_h = (f64::from(src_h) * scale).floor() as u32;

    let dst_w = (raw_w & !1).clamp(2, MAX_VIEWPORT_WIDTH);
    let dst_h = (raw_h & !1).clamp(2, MAX_VIEWPORT_HEIGHT);
    (dst_w, dst_h)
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
        assert!((frame.pts_sec - 1.25).abs() < 1e-12);
        assert_eq!(frame.generation, 1);
        assert_eq!(frame.rgba.as_ptr(), src_ptr);
        assert!(frame.rgba.iter().all(|&b| b == 0xAA));
    }
}
