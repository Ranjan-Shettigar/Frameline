//! `nice-plug-egui` (`wgpu`) viewport, dual-zone auto-hide overlays, Free-Play trim markers,
//! frosted pill transport controls, and rotary volume knob for `Frameline`.

use crate::SharedPluginState;
use crate::drop_target::{DropTargetGuard, query_parent_and_child_client_sizes};
use crate::gpu_video::GpuVideoPresenter;
use crate::params::{
    MAX_EDITOR_HEIGHT, MAX_EDITOR_WIDTH, MIN_EDITOR_HEIGHT, MIN_EDITOR_WIDTH, PlaybackModeParam,
};
use egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Image, Key as EguiKey, Label, Mesh, Rect,
    RichText, Sense, Shape, Stroke, Ui, UiBuilder, Vec2, epaint::PathShape, load::SizedTexture,
    pos2,
};
use nice_plug::context::gui::GuiContext;
use nice_plug::prelude::*;
use nice_plug_egui::baseview::{HandlerError, WindowSize};
use nice_plug_egui::{Frame, Key as BaseviewKey, KeyCapture, NiceEguiApp};
use raw_window_handle::HasWindowHandle;
use std::f32::consts::{FRAC_PI_2, PI, TAU};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use video_player_media::{FrameReceiver, MediaCommand, MediaMetadata, MediaStatus};
use video_player_sync::{FreePlayCommand, Seconds};

const VIEWPORT_HINT_HYSTERESIS_PX: i32 = 8;
const VIEWPORT_RESIZE_DEBOUNCE: Duration = Duration::from_millis(180);
const SCRUB_SEEK_MIN_STEP_SEC: f64 = 0.025;
const SCRUB_SEND_MIN_INTERVAL: Duration = Duration::from_millis(33);
const MIN_TRIM_SPAN_SEC: f64 = 0.010;
const PLAYHEAD_REFRESH_INTERVAL: Duration = Duration::from_millis(8);
const PLAYHEAD_MINI_REFRESH_INTERVAL: Duration = Duration::from_millis(16);
const OVERLAY_HOLD_DELAY: Duration = Duration::from_millis(1200);
const OVERLAY_FADE_SPEED_IN: f32 = 16.0;
const OVERLAY_FADE_SPEED_OUT: f32 = 11.0;
const SEEK_HOVER_SPEED: f32 = 20.0;

const BG_CANVAS: Color32 = Color32::from_rgb(0x20, 0x26, 0x2b);
const BG_VIDEO: Color32 = Color32::from_rgb(0x0b, 0x0d, 0x0f);
const OVERLAY_BASE_RGB: (u8, u8, u8) = (0x0b, 0x0d, 0x0f);
const OVERLAY_MAX_ALPHA: u8 = 235; // rgba(11, 13, 15, 0.92)
const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xe8, 0xed, 0xf0);
const TEXT_SECONDARY: Color32 = Color32::from_rgb(0xc4, 0xcc, 0xd2);
const TEXT_MUTED: Color32 = Color32::from_rgb(0x9a, 0xa7, 0xb2);
const BTN_NEUTRAL: Color32 = Color32::from_rgb(0x35, 0x40, 0x4a);
const BTN_DISABLED_FG: Color32 = Color32::from_rgb(0x6f, 0x7c, 0x87);
const ACCENT_ORANGE: Color32 = Color32::from_rgb(0xff, 0x9b, 0x3d);
const TOGGLE_ON_FG: Color32 = Color32::from_rgb(0xff, 0xb0, 0x66);
const TRIM_START_MARKER: Color32 = Color32::WHITE;
const TRIM_START_BTN: Color32 = Color32::WHITE;
const TRIM_END_MARKER: Color32 = Color32::from_rgb(0xff, 0x3b, 0x3b);
const TRIM_END_BTN: Color32 = Color32::from_rgb(0xff, 0x3b, 0x3b);
const CLEAR_HOVER_FG: Color32 = Color32::from_rgb(0xff, 0x3b, 0x3b);
const MUTE_ACTIVE: Color32 = Color32::from_rgb(0xe0, 0x5a, 0x5a);
const TOOLTIP_BG: Color32 = Color32::from_rgb(0x0b, 0x0d, 0x0f);
const ERROR_BANNER_BG: Color32 = Color32::from_rgb(0x5a, 0x18, 0x18);
const KNOB_WHITE: Color32 = Color32::WHITE;
const KNOB_GREEN: Color32 = Color32::from_rgb(0x3d, 0xd6, 0x8c);
const KNOB_YELLOW: Color32 = Color32::from_rgb(0xff, 0xd2, 0x3f);
const KNOB_RED: Color32 = Color32::from_rgb(0xff, 0x3b, 0x3b);

// Industry-standard pro-audio gain color stops across [-60 dB, +12 dB] (72 dB span):
// White (-60..-36 dB) -> Green (-12..0 dB unity) -> Yellow (+6 dB boost) -> Red (+12 dB max).
const VOLUME_COLOR_STOPS: [(f32, Color32); 6] = [
    (0.0, KNOB_WHITE),          // -60 dB
    (24.0 / 72.0, KNOB_WHITE),  // -36 dB
    (48.0 / 72.0, KNOB_GREEN),  // -12 dB
    (60.0 / 72.0, KNOB_GREEN),  //   0 dB
    (66.0 / 72.0, KNOB_YELLOW), //  +6 dB
    (1.0, KNOB_RED),            // +12 dB
];

// Pre-multiplied RGBA constants for frosted glass pill controls and seek bar layers.
const GLASS_FILL: Color32 = Color32::from_rgba_premultiplied(20, 20, 20, 20); // rgba(255,255,255,0.08)
const GLASS_BORDER: Color32 = Color32::from_rgba_premultiplied(41, 41, 41, 41); // rgba(255,255,255,0.16)
const GLASS_HIGHLIGHT: Color32 = Color32::from_rgba_premultiplied(36, 36, 36, 36); // rgba(255,255,255,0.14)
const GLASS_BTN_HOVER: Color32 = Color32::from_rgba_premultiplied(31, 31, 31, 31); // rgba(255,255,255,0.12)
const GLASS_SHADOW: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 96);
const GLASS_SEP: Color32 = Color32::from_rgba_premultiplied(46, 46, 46, 46); // rgba(255,255,255,0.18)
const SEEK_RAIL_BG: Color32 = Color32::from_rgba_premultiplied(64, 64, 64, 64); // rgba(255,255,255,0.25)
const SEEK_TRIM_BG: Color32 = Color32::from_rgba_premultiplied(115, 115, 115, 115); // rgba(255,255,255,0.45)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrimDragHandle {
    Start,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum HostSizeSync {
    Idle,
    CheckParent,
    RequestTarget(Vec2),
    VerifyParentFit { remaining_checks: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct HostSizeStep {
    next_state: HostSizeSync,
    inner_size_cmd: Option<Vec2>,
    retry_after_16ms: bool,
}

fn step_host_size_sync(
    state: HostSizeSync,
    sizes: Option<((i32, i32), (i32, i32))>,
    target: Vec2,
    pixels_per_point: f32,
) -> HostSizeStep {
    let ppp = pixels_per_point.max(0.5);
    match state {
        HostSizeSync::Idle => HostSizeStep {
            next_state: HostSizeSync::Idle,
            inner_size_cmd: None,
            retry_after_16ms: false,
        },
        HostSizeSync::CheckParent => {
            let Some(((parent_w, parent_h), (child_w, child_h))) = sizes else {
                return HostSizeStep {
                    next_state: HostSizeSync::Idle,
                    inner_size_cmd: None,
                    retry_after_16ms: false,
                };
            };

            let exp_w = (target.x * ppp).round() as i32;
            let exp_h = (target.y * ppp).round() as i32;
            let parent_matches_child =
                (parent_w - child_w).abs() <= 2 && (parent_h - child_h).abs() <= 2;
            let parent_matches_expected =
                (parent_w - exp_w).abs() <= 4 && (parent_h - exp_h).abs() <= 4;

            if parent_matches_child && parent_matches_expected {
                return HostSizeStep {
                    next_state: HostSizeSync::Idle,
                    inner_size_cmd: None,
                    retry_after_16ms: false,
                };
            }

            // If baseview already sized the child HWND to `exp` while the host opened its parent
            // wrapper at unscaled `getSize()` (common in Per-Monitor DPI hosts like FL Studio),
            // first match the child to the parent so `baseview`'s size-equality guard does not
            // swallow the subsequent `RequestTarget` `IPlugFrame::resizeView`.
            if (child_w - exp_w).abs() <= 2 && (child_h - exp_h).abs() <= 2 {
                let parent_logical = Vec2::new(
                    (parent_w as f32 / ppp).max(64.0),
                    (parent_h as f32 / ppp).max(64.0),
                );
                HostSizeStep {
                    next_state: HostSizeSync::RequestTarget(target),
                    inner_size_cmd: Some(parent_logical),
                    retry_after_16ms: false,
                }
            } else {
                HostSizeStep {
                    next_state: HostSizeSync::VerifyParentFit {
                        remaining_checks: 1,
                    },
                    inner_size_cmd: Some(target),
                    retry_after_16ms: false,
                }
            }
        }
        HostSizeSync::RequestTarget(req_target) => HostSizeStep {
            next_state: HostSizeSync::VerifyParentFit {
                remaining_checks: 1,
            },
            inner_size_cmd: Some(req_target),
            retry_after_16ms: false,
        },
        HostSizeSync::VerifyParentFit { remaining_checks } => {
            let Some(((parent_w, parent_h), (child_w, child_h))) = sizes else {
                return HostSizeStep {
                    next_state: HostSizeSync::Idle,
                    inner_size_cmd: None,
                    retry_after_16ms: false,
                };
            };

            if (parent_w - child_w).abs() <= 2 && (parent_h - child_h).abs() <= 2 {
                HostSizeStep {
                    next_state: HostSizeSync::Idle,
                    inner_size_cmd: None,
                    retry_after_16ms: false,
                }
            } else if remaining_checks > 0 {
                HostSizeStep {
                    next_state: HostSizeSync::VerifyParentFit {
                        remaining_checks: remaining_checks - 1,
                    },
                    inner_size_cmd: None,
                    retry_after_16ms: true,
                }
            } else {
                // Host declined to grow its wrapper frame; clamp child to the host's client
                // area so nothing clips off-screen and Windows stops re-invalidating `WM_PAINT`.
                let fit_logical = Vec2::new(
                    (parent_w as f32 / ppp).max(64.0),
                    (parent_h as f32 / ppp).max(64.0),
                );
                HostSizeStep {
                    next_state: HostSizeSync::Idle,
                    inner_size_cmd: Some(fit_logical),
                    retry_after_16ms: false,
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ControlMetrics {
    pad_x: f32,
    pad_bottom: f32,
    btn: f32,
    pill_pad: f32,
    pill_btn_gap: f32,
    sep_margin: f32,
    sep_h: f32,
    row_gap_y: f32,
    seek_row_h: f32,
    show_side_buttons: bool,
    show_side_times: bool,
    time_font: f32,
    center_time_pad_x: f32,
    knob_arc_r: f32,
    knob_stroke: f32,
    header_h: f32,
    show_specs: bool,
    show_clear_text: bool,
}

impl ControlMetrics {
    fn for_size(width: f32, height: f32) -> Self {
        let height_pad = (height * 0.052).clamp(8.0, 32.0);
        let mut metrics = if width >= 520.0 {
            Self {
                pad_x: 16.0,
                pad_bottom: height_pad,
                btn: 28.0,
                pill_pad: 2.5,
                pill_btn_gap: 2.0,
                sep_margin: 3.5,
                sep_h: 16.0,
                row_gap_y: 10.0,
                seek_row_h: 16.0,
                show_side_buttons: true,
                show_side_times: true,
                time_font: 13.0,
                center_time_pad_x: 9.0,
                knob_arc_r: 10.8,
                knob_stroke: 2.2,
                header_h: 40.0,
                show_specs: true,
                show_clear_text: true,
            }
        } else if width >= 300.0 {
            Self {
                pad_x: 10.0,
                pad_bottom: height_pad.min(20.0),
                btn: 28.0,
                pill_pad: 2.5,
                pill_btn_gap: 1.5,
                sep_margin: 2.5,
                sep_h: 16.0,
                row_gap_y: 8.0,
                seek_row_h: 16.0,
                show_side_buttons: width >= 330.0,
                show_side_times: false,
                time_font: 12.5,
                center_time_pad_x: if width >= 400.0 { 7.0 } else { 5.0 },
                knob_arc_r: 10.8,
                knob_stroke: 2.2,
                header_h: 34.0,
                show_specs: false,
                show_clear_text: width >= 350.0,
            }
        } else {
            Self {
                pad_x: 6.0,
                pad_bottom: height_pad.min(10.0),
                btn: 24.0,
                pill_pad: 2.0,
                pill_btn_gap: 1.0,
                sep_margin: 2.0,
                sep_h: 13.0,
                row_gap_y: 6.0,
                seek_row_h: 14.0,
                show_side_buttons: false,
                show_side_times: false,
                time_font: 11.5,
                center_time_pad_x: 5.0,
                knob_arc_r: 9.0,
                knob_stroke: 1.9,
                header_h: 30.0,
                show_specs: false,
                show_clear_text: false,
            }
        };

        if height < 200.0 {
            metrics.pad_bottom = metrics.pad_bottom.min(6.0);
            metrics.row_gap_y = metrics.row_gap_y.min(5.0);
            metrics.seek_row_h = metrics.seek_row_h.min(14.0);
            metrics.header_h = metrics.header_h.min(30.0);
        }
        metrics
    }

    #[inline]
    fn icon_scale(&self) -> f32 {
        if self.btn >= 28.0 { 0.98 } else { 0.82 }
    }

    #[inline]
    fn pill_h(&self) -> f32 {
        self.btn + self.pill_pad * 2.0
    }

    #[inline]
    fn bottom_content_height(&self) -> f32 {
        self.pad_bottom + self.pill_h() * 2.0 + self.row_gap_y * 2.0 + self.seek_row_h
    }
}

/// Embedded `egui` editor application for `Frameline`.
pub struct VideoPlayerApp {
    shared: Arc<SharedPluginState>,
    gui_context: Option<GuiContext>,
    egui_ctx: Option<egui::Context>,
    frame_rx: Option<FrameReceiver>,
    gpu_video: Option<GpuVideoPresenter>,
    drop_target: Option<DropTargetGuard>,
    file_dialog_open: Arc<AtomicBool>,
    last_viewport_hint: (u32, u32),
    pending_viewport_hint: Option<((u32, u32), Instant)>,
    dismissed_error: Option<String>,
    free_play_scrub_sec: f64,
    last_sent_scrub_sec: f64,
    scrubbing: bool,
    scrub_was_playing: bool,
    last_scrub_sent_at: Option<Instant>,
    cached_status: MediaStatus,
    cached_status_gen: u64,
    cached_specs: String,
    trim_drag: Option<TrimDragHandle>,
    trim_start_preview_sec: f64,
    trim_end_preview_sec: Option<f64>,
    last_sent_trim_sec: f64,
    knob_dragging: bool,
    top_overlay_alpha: f32,
    bottom_overlay_alpha: f32,
    top_last_active_at: Option<Instant>,
    bottom_last_active_at: Option<Instant>,
    seek_hover_t: f32,
    last_overlay_tick: Option<Instant>,
    applied_size_restore_gen: u64,
    initial_logical_size: Vec2,
    host_size_sync: HostSizeSync,
    resize_start_size: Option<Vec2>,
}

impl VideoPlayerApp {
    /// Creates a new editor app referencing `shared`.
    pub fn new(shared: Arc<SharedPluginState>) -> Self {
        let initial_size_restore_gen = shared.params.editor_size.restore_gen();
        let (w, h) = shared.params.editor_size.get();
        Self {
            shared,
            gui_context: None,
            egui_ctx: None,
            frame_rx: None,
            gpu_video: None,
            drop_target: None,
            file_dialog_open: Arc::new(AtomicBool::new(false)),
            last_viewport_hint: (0, 0),
            pending_viewport_hint: None,
            dismissed_error: None,
            free_play_scrub_sec: 0.0,
            last_sent_scrub_sec: 0.0,
            scrubbing: false,
            scrub_was_playing: false,
            last_scrub_sent_at: None,
            cached_status: MediaStatus::Empty,
            cached_status_gen: u64::MAX,
            cached_specs: String::new(),
            trim_drag: None,
            trim_start_preview_sec: 0.0,
            trim_end_preview_sec: None,
            last_sent_trim_sec: 0.0,
            knob_dragging: false,
            top_overlay_alpha: 1.0,
            bottom_overlay_alpha: 1.0,
            top_last_active_at: None,
            bottom_last_active_at: None,
            seek_hover_t: 0.0,
            last_overlay_tick: None,
            applied_size_restore_gen: initial_size_restore_gen,
            initial_logical_size: Vec2::new(w, h),
            host_size_sync: HostSizeSync::Idle,
            resize_start_size: None,
        }
    }

    fn refresh_cached_status(&mut self) {
        let status_gen = self.shared.media_status_gen();
        if status_gen != self.cached_status_gen {
            self.cached_status_gen = status_gen;
            self.cached_status = self.shared.media_status();
            self.cached_specs = match &self.cached_status {
                MediaStatus::Ready { metadata } => format_metadata_specs(metadata),
                _ => String::new(),
            };
        }
    }

    fn end_knob_drag_if_active(&mut self) {
        if self.knob_dragging {
            self.knob_dragging = false;
            if let Some(gui_ctx) = &self.gui_context {
                gui_ctx
                    .param_setter()
                    .end_set_parameter(&self.shared.params.video_gain_db);
            }
        }
    }

    fn sync_host_window_size(&mut self, ui: &mut Ui, frame: &Frame) {
        if matches!(self.host_size_sync, HostSizeSync::Idle) {
            return;
        }
        let sizes = frame
            .baseview_window()
            .window_handle()
            .ok()
            .and_then(|h| query_parent_and_child_client_sizes(h.as_raw()));
        let step = step_host_size_sync(
            self.host_size_sync,
            sizes,
            self.initial_logical_size,
            ui.pixels_per_point(),
        );
        self.host_size_sync = step.next_state;
        if let Some(cmd) = step.inner_size_cmd {
            ui.send_viewport_cmd(egui::ViewportCommand::InnerSize(cmd));
        }
        if step.retry_after_16ms {
            ui.ctx().request_repaint_after(Duration::from_millis(16));
        }
    }

    fn handle_keyboard(&mut self, ui: &Ui, frame: &mut Frame) {
        let is_free_play = self.shared.params.mode.value() == PlaybackModeParam::FreePlay;
        if ui.ctx().text_edit_focused() {
            frame.set_key_capture(KeyCapture::CaptureAll);
            return;
        }

        if is_free_play {
            frame.set_key_capture(KeyCapture::CaptureKeys(vec![BaseviewKey::Character(
                " ".to_string(),
            )]));
        } else {
            frame.set_key_capture(KeyCapture::IgnoreAll);
            return;
        }

        let focused = ui.input(|i| i.focused);
        let mut toggle_space = false;
        ui.input_mut(|i| {
            i.events.retain(|ev| match ev {
                egui::Event::Key {
                    key: EguiKey::Space,
                    pressed,
                    repeat,
                    modifiers,
                    ..
                } => {
                    if focused && *pressed && !*repeat && modifiers.is_none() {
                        toggle_space = true;
                    }
                    false
                }
                egui::Event::Text(text) if focused && text == " " => false,
                _ => true,
            });
        });

        let has_duration = matches!(
            &self.cached_status,
            MediaStatus::Ready { metadata } if metadata.duration.is_some_and(|d| d.as_f64() > 0.0)
        );
        if toggle_space && has_duration {
            self.scrub_was_playing = false;
            let next_playing = !self.shared.free_play_playing();
            self.shared
                .send_free_play_command(FreePlayCommand::SetPlaying(next_playing));
        }
    }

    fn update_overlay_alpha(&mut self, ui: &Ui, root_rect: Rect, metrics: &ControlMetrics) -> f32 {
        let now = Instant::now();
        let raw_dt = self
            .last_overlay_tick
            .replace(now)
            .map_or(0.0_f32, |prev| (now - prev).as_secs_f32());
        // Coming out of an idle sleep: start smoothly from 1/120 s instead of jumping 0.1 s (40%).
        let dt = if raw_dt > 0.05 {
            1.0 / 120.0
        } else {
            raw_dt.max(0.0)
        };

        let is_playing = self.shared.playback_target.is_playing();
        let pointer_pos = ui.input(|i| i.pointer.hover_pos());
        let pointer_inside = pointer_pos.is_some_and(|p| root_rect.contains(p));
        let bottom_zone_h = 210.0_f32
            .min(root_rect.height() * 0.62)
            .max(metrics.bottom_content_height() + 20.0)
            .min(root_rect.height());
        let pointer_in_bottom = pointer_pos
            .is_some_and(|p| root_rect.contains(p) && p.y >= root_rect.bottom() - bottom_zone_h);

        let interaction_lock = !matches!(&self.cached_status, MediaStatus::Ready { .. })
            || !is_playing
            || self.scrubbing
            || self.trim_drag.is_some()
            || self.knob_dragging
            || self.file_dialog_open.load(Ordering::Acquire);

        let top_wait = step_zone_overlay(
            &mut self.top_overlay_alpha,
            &mut self.top_last_active_at,
            interaction_lock || pointer_inside,
            now,
            dt,
        );
        let bottom_wait = step_zone_overlay(
            &mut self.bottom_overlay_alpha,
            &mut self.bottom_last_active_at,
            interaction_lock || pointer_in_bottom,
            now,
            dt,
        );

        match (top_wait, bottom_wait) {
            (Some(w), _) | (_, Some(w)) if w.is_zero() => ui.ctx().request_repaint(),
            (Some(a), Some(b)) => ui.ctx().request_repaint_after(a.min(b)),
            (Some(w), None) | (None, Some(w)) => ui.ctx().request_repaint_after(w),
            (None, None) => {}
        }

        dt
    }

    fn pull_and_upload_frame(&mut self, frame: &Frame) {
        let render_state = frame.wgpu_render_state();
        let gpu = self
            .gpu_video
            .get_or_insert_with(|| GpuVideoPresenter::new(render_state));

        if matches!(
            &self.cached_status,
            MediaStatus::Empty | MediaStatus::Error { .. }
        ) {
            gpu.clear(render_state);
            return;
        }
        if self.frame_rx.is_none() {
            self.frame_rx = self.shared.take_pending_frame_rx();
        }
        let Some(frame_rx) = &mut self.frame_rx else {
            return;
        };

        let _fresh = frame_rx.poll_latest();
        let current = frame_rx.current();
        let _ = gpu.present_frame(render_state, current);
    }

    fn update_viewport_hint(&mut self, ui: &Ui, root_rect: Rect) {
        let ppp = ui.pixels_per_point();
        let phys_w = (root_rect.width() * ppp).round().max(64.0) as u32;
        let phys_h = (root_rect.height() * ppp).round().max(64.0) as u32;

        if self.last_viewport_hint == (0, 0) {
            self.last_viewport_hint = (phys_w, phys_h);
            self.pending_viewport_hint = None;
            self.shared
                .send_media_command(MediaCommand::SetViewportHint {
                    width: phys_w,
                    height: phys_h,
                });
            return;
        }

        let dw = (phys_w as i32 - self.last_viewport_hint.0 as i32).abs();
        let dh = (phys_h as i32 - self.last_viewport_hint.1 as i32).abs();
        if dw <= VIEWPORT_HINT_HYSTERESIS_PX && dh <= VIEWPORT_HINT_HYSTERESIS_PX {
            self.pending_viewport_hint = None;
            return;
        }

        // Debounce `SetViewportHint` during live resize drags so GPU linear filtering scales the
        // existing video texture smoothly without tearing down `swscale` on every pixel delta.
        let now = Instant::now();
        match self.pending_viewport_hint {
            Some((prev_target, changed_at))
                if (phys_w as i32 - prev_target.0 as i32).abs() <= VIEWPORT_HINT_HYSTERESIS_PX
                    && (phys_h as i32 - prev_target.1 as i32).abs()
                        <= VIEWPORT_HINT_HYSTERESIS_PX =>
            {
                if now.duration_since(changed_at) >= VIEWPORT_RESIZE_DEBOUNCE {
                    self.last_viewport_hint = (phys_w, phys_h);
                    self.pending_viewport_hint = None;
                    self.shared
                        .send_media_command(MediaCommand::SetViewportHint {
                            width: phys_w,
                            height: phys_h,
                        });
                } else {
                    ui.ctx().request_repaint_after(VIEWPORT_RESIZE_DEBOUNCE);
                }
            }
            _ => {
                self.pending_viewport_hint = Some(((phys_w, phys_h), now));
                ui.ctx().request_repaint_after(VIEWPORT_RESIZE_DEBOUNCE);
            }
        }
    }

    fn spawn_file_picker(&self) {
        if self
            .file_dialog_open
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let shared = Arc::clone(&self.shared);
        let flag = Arc::clone(&self.file_dialog_open);
        if let Err(err) = std::thread::Builder::new()
            .name("frameline-file-picker".to_string())
            .spawn(move || {
                let picked = rfd::FileDialog::new()
                    .add_filter(
                        "Video Files",
                        &["mp4", "mov", "mkv", "avi", "webm", "m4v", "mpg", "mpeg"],
                    )
                    .pick_file();
                flag.store(false, Ordering::Release);
                if let Some(path) = picked {
                    shared.load_video_file(path);
                }
            })
        {
            self.file_dialog_open.store(false, Ordering::Release);
            tracing::warn!(error = %err, "failed to spawn native file picker thread");
        }
    }

    fn render_video_canvas(&mut self, ui: &mut Ui, root_rect: Rect, metrics: &ControlMetrics) {
        let active_tex = self
            .gpu_video
            .as_ref()
            .and_then(GpuVideoPresenter::current_texture);
        let canvas_bg = if active_tex.is_some() {
            BG_VIDEO
        } else {
            BG_CANVAS
        };
        ui.painter().rect_filled(root_rect, 0.0, canvas_bg);
        self.update_viewport_hint(ui, root_rect);

        if let Some((tex_id, (tw, th))) = active_tex {
            let aspect = match &self.cached_status {
                MediaStatus::Ready { metadata } if metadata.height > 0 => {
                    metadata.width as f32 / metadata.height as f32
                }
                _ if th > 0 => tw as f32 / th as f32,
                _ => 16.0 / 9.0,
            };
            let fitted = fit_aspect_rect(root_rect, aspect);
            Image::new(SizedTexture::new(tex_id, fitted.size())).paint_at(ui, fitted);
        } else {
            let bottom_reserved = metrics.bottom_content_height() + 8.0;
            let top_clear = if matches!(&self.cached_status, MediaStatus::Empty) {
                root_rect.top()
            } else {
                (root_rect.top() + metrics.header_h + 4.0).min(root_rect.bottom())
            };
            let bottom_clear = (root_rect.bottom() - bottom_reserved).max(top_clear);
            let prompt = match &self.cached_status {
                MediaStatus::Loading { path } => {
                    format!("Loading {}...", file_name_str(path))
                }
                _ if root_rect.width() < 280.0 => "Drop video or click Open".to_string(),
                _ => "Drop a video file here or click Open...".to_string(),
            };
            let center = if bottom_clear > top_clear + 20.0 {
                pos2(root_rect.center().x, (top_clear + bottom_clear) * 0.5)
            } else {
                root_rect.center()
            };
            let font_size = if root_rect.width() < 300.0 {
                12.5
            } else {
                14.0
            };
            ui.painter().text(
                center,
                Align2::CENTER_CENTER,
                prompt,
                FontId::proportional(font_size),
                TEXT_SECONDARY,
            );
        }
    }

    fn render_top_overlay(&mut self, ui: &mut Ui, root_rect: Rect, metrics: &ControlMetrics) {
        if matches!(&self.cached_status, MediaStatus::Empty) {
            self.dismissed_error = None;
            return;
        }
        let alpha = self.top_overlay_alpha;
        if alpha <= 0.01 {
            return;
        }

        let eased = ease_out_cubic(alpha);
        let y_off = -8.0 * (1.0 - eased);
        let grad_h = 96.0_f32.min(root_rect.height() * 0.36);
        let grad_rect = Rect::from_min_size(
            pos2(root_rect.left(), root_rect.top() + y_off),
            Vec2::new(root_rect.width(), grad_h),
        );
        let top_col = Color32::from_rgba_unmultiplied(
            OVERLAY_BASE_RGB.0,
            OVERLAY_BASE_RGB.1,
            OVERLAY_BASE_RGB.2,
            ((f32::from(OVERLAY_MAX_ALPHA)) * alpha).round() as u8,
        );
        paint_vertical_gradient(ui, grad_rect, top_col, Color32::TRANSPARENT);

        let content_left = root_rect.left() + metrics.pad_x;
        let mut right_cursor = root_rect.right() - metrics.pad_x;
        let header_center_y = root_rect.top() + y_off + metrics.header_h * 0.5;

        // 1) Optional Clear button (trash icon + "Clear" label) on far right.
        if matches!(
            &self.cached_status,
            MediaStatus::Ready { .. } | MediaStatus::Error { .. }
        ) {
            let clear_h = if metrics.btn >= 28.0 { 28.0 } else { 24.0 };
            let clear_w = if metrics.show_clear_text { 66.0 } else { 26.0 };
            let clear_rect = Rect::from_min_size(
                pos2(right_cursor - clear_w, header_center_y - clear_h * 0.5),
                Vec2::new(clear_w, clear_h),
            );
            let resp = ui.interact(
                clear_rect,
                ui.make_persistent_id("vp_clear_btn"),
                Sense::click(),
            );
            set_hover_tooltip(&resp, "Clear video");
            if resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            let hover_t = ui.ctx().animate_bool_with_time_and_easing(
                resp.id,
                resp.hovered(),
                0.12,
                egui::emath::easing::cubic_out,
            );
            let fg_base = lerp_color_rgb(TEXT_PRIMARY, CLEAR_HOVER_FG, hover_t);
            let fg = with_alpha(fg_base, alpha);
            if metrics.show_clear_text {
                paint_trash_icon(
                    ui,
                    pos2(clear_rect.left() + 13.0, clear_rect.center().y),
                    metrics.icon_scale(),
                    fg,
                );
                ui.painter().text(
                    pos2(clear_rect.left() + 25.0, clear_rect.center().y),
                    Align2::LEFT_CENTER,
                    "Clear",
                    FontId::proportional(12.5),
                    fg,
                );
            } else {
                paint_trash_icon(ui, clear_rect.center(), metrics.icon_scale(), fg);
            }
            if resp.clicked() {
                self.scrubbing = false;
                self.scrub_was_playing = false;
                self.trim_drag = None;
                self.trim_start_preview_sec = 0.0;
                self.trim_end_preview_sec = None;
                self.shared.unload_video();
            }
            right_cursor = clear_rect.left() - 10.0;
        }

        // 2) Optional non-wrapping video specs to the left of Clear.
        if metrics.show_specs && !self.cached_specs.is_empty() {
            let specs_color = with_alpha(TEXT_SECONDARY, alpha);
            let galley = ui.painter().layout_no_wrap(
                self.cached_specs.clone(),
                FontId::proportional(12.0),
                specs_color,
            );
            let specs_w = galley.size().x;
            if right_cursor - specs_w > content_left + 110.0 {
                let specs_pos = pos2(
                    right_cursor - specs_w,
                    header_center_y - galley.size().y * 0.5,
                );
                ui.painter().galley(specs_pos, galley, specs_color);
                right_cursor -= specs_w + 12.0;
            }
        }

        // 3) Truncated title in remaining left space.
        let title_max_x = right_cursor.max(content_left + 32.0);
        let title_rect = Rect::from_min_max(
            pos2(content_left, header_center_y - 12.0),
            pos2(title_max_x, header_center_y + 12.0),
        );
        let (title_text, title_color) = match &self.cached_status {
            MediaStatus::Empty => ("No video loaded".to_string(), TEXT_MUTED),
            MediaStatus::Loading { path } => {
                (format!("Loading {}...", file_name_str(path)), TEXT_PRIMARY)
            }
            MediaStatus::Ready { metadata } => (file_name_str(&metadata.path), TEXT_PRIMARY),
            MediaStatus::Error { path, .. } => (
                path.as_ref()
                    .map(|p| format!("Error: {}", file_name_str(p)))
                    .unwrap_or_else(|| "Media error".to_string()),
                MUTE_ACTIVE,
            ),
        };
        let title_size = if root_rect.width() >= 440.0 {
            15.0
        } else if root_rect.width() >= 300.0 {
            13.5
        } else {
            12.0
        };
        let mut title_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(title_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        title_ui.set_clip_rect(title_rect);
        title_ui.add(
            Label::new(
                RichText::new(title_text)
                    .size(title_size)
                    .strong()
                    .color(with_alpha(title_color, alpha)),
            )
            .truncate(),
        );

        // 4) Error banner below header if un-dismissed.
        if let MediaStatus::Error { message, .. } = &self.cached_status
            && self.dismissed_error.as_deref() != Some(message.as_str())
        {
            let banner_rect = Rect::from_min_max(
                pos2(
                    content_left,
                    root_rect.top() + y_off + metrics.header_h + 2.0,
                ),
                pos2(
                    root_rect.right() - metrics.pad_x,
                    root_rect.top() + y_off + metrics.header_h + 28.0,
                ),
            );
            ui.painter()
                .rect_filled(banner_rect, CornerRadius::same(5), ERROR_BANNER_BG);
            let dismiss_rect = Rect::from_min_size(
                pos2(banner_rect.right() - 60.0, banner_rect.top() + 3.0),
                Vec2::new(56.0, banner_rect.height() - 6.0),
            );
            let dismiss_resp = ui.interact(
                dismiss_rect,
                ui.make_persistent_id("vp_dismiss_err"),
                Sense::click(),
            );
            if dismiss_resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            let dismiss_hover_t = ui.ctx().animate_bool_with_time_and_easing(
                dismiss_resp.id,
                dismiss_resp.hovered(),
                0.12,
                egui::emath::easing::cubic_out,
            );
            ui.painter().rect_filled(
                dismiss_rect,
                CornerRadius::same(4),
                lerp_color_rgb(
                    BTN_NEUTRAL,
                    hover_brighten(BTN_NEUTRAL, true),
                    dismiss_hover_t,
                ),
            );
            ui.painter().text(
                dismiss_rect.center(),
                Align2::CENTER_CENTER,
                "Dismiss",
                FontId::proportional(11.5),
                TEXT_PRIMARY,
            );

            let err_text_rect = Rect::from_min_max(
                pos2(banner_rect.left() + 8.0, banner_rect.top() + 2.0),
                pos2(
                    (dismiss_rect.left() - 8.0).max(banner_rect.left() + 24.0),
                    banner_rect.bottom() - 2.0,
                ),
            );
            let mut err_ui = ui.new_child(
                UiBuilder::new()
                    .max_rect(err_text_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            err_ui.set_clip_rect(err_text_rect);
            err_ui
                .add(Label::new(RichText::new(message).size(12.0).color(TEXT_PRIMARY)).truncate());

            if dismiss_resp.clicked() {
                self.dismissed_error = Some(message.clone());
            }
        } else if !matches!(&self.cached_status, MediaStatus::Error { .. }) {
            self.dismissed_error = None;
        }
    }

    fn render_bottom_overlay(
        &mut self,
        ui: &mut Ui,
        root_rect: Rect,
        metrics: &ControlMetrics,
        dt: f32,
        setter: &ParamSetter<'_>,
    ) {
        let duration_sec = match &self.cached_status {
            MediaStatus::Ready { metadata } => metadata.duration.map_or(0.0, Seconds::as_f64),
            _ => 0.0,
        };
        let is_free_play = self.shared.params.mode.value() == PlaybackModeParam::FreePlay;
        let interactive_free_play = is_free_play && duration_sec > 0.0;

        let display_pos = if is_free_play {
            if self.scrubbing {
                self.free_play_scrub_sec.clamp(0.0, duration_sec.max(0.0))
            } else {
                let live = if self.shared.playback_target.is_playing() {
                    self.shared.playback_target.live_playhead_seconds()
                } else {
                    self.shared.free_play_position_sec()
                };
                self.free_play_scrub_sec = live.clamp(0.0, duration_sec.max(0.0));
                self.free_play_scrub_sec
            }
        } else {
            self.scrubbing = false;
            self.scrub_was_playing = false;
            self.trim_drag = None;
            let pos = self.shared.playback_target.live_playhead_seconds();
            if duration_sec > 0.0 {
                pos.clamp(0.0, duration_sec)
            } else {
                pos
            }
        };

        let (eff_start, eff_end) = self.resolve_effective_trim(duration_sec, is_free_play);
        let alpha = self.bottom_overlay_alpha;
        if duration_sec > 0.0 {
            let mini_alpha = (1.0 - alpha).clamp(0.0, 1.0);
            if mini_alpha > 0.01 {
                paint_mini_progress_bar(
                    ui,
                    root_rect,
                    is_free_play,
                    display_pos,
                    eff_start,
                    eff_end,
                    duration_sec,
                    mini_alpha,
                );
            }
        }

        if alpha <= 0.01 {
            return;
        }

        let eased = ease_out_cubic(alpha);
        let y_off = 8.0 * (1.0 - eased);
        let content_h = metrics.bottom_content_height();
        let grad_h = 210.0_f32
            .min(root_rect.height() * 0.62)
            .max(content_h + 20.0)
            .min(root_rect.height());
        let grad_rect = Rect::from_min_max(
            pos2(root_rect.left(), root_rect.bottom() - grad_h + y_off),
            pos2(root_rect.right(), root_rect.bottom() + y_off),
        );
        let bottom_col = Color32::from_rgba_unmultiplied(
            OVERLAY_BASE_RGB.0,
            OVERLAY_BASE_RGB.1,
            OVERLAY_BASE_RGB.2,
            ((f32::from(OVERLAY_MAX_ALPHA)) * alpha).round() as u8,
        );
        paint_vertical_gradient(ui, grad_rect, Color32::TRANSPARENT, bottom_col);

        let inner_left = root_rect.left() + metrics.pad_x;
        let inner_right = (root_rect.right() - metrics.pad_x).max(inner_left + 180.0);
        let pill_h = metrics.pill_h();

        let row3_y = root_rect.bottom() - metrics.pad_bottom - pill_h + y_off;
        let seek_y = row3_y - metrics.row_gap_y - metrics.seek_row_h;
        let row1_y = seek_y - metrics.row_gap_y - pill_h;

        let btn = metrics.btn;
        let pad = metrics.pill_pad;
        let bgap = metrics.pill_btn_gap;
        let sep_w = 1.0 + metrics.sep_margin * 2.0;
        let icon_scale = metrics.icon_scale();

        // --- Row 1: Floating Open Pill (left) + Floating Mute & Volume Pill (right) ---
        let open_pill_w = pad * 2.0 + btn;
        let open_pill_rect =
            Rect::from_min_size(pos2(inner_left, row1_y), Vec2::new(open_pill_w, pill_h));
        paint_glass_pill(ui, open_pill_rect, alpha);

        let open_rect = Rect::from_min_size(
            pos2(open_pill_rect.left() + pad, row1_y + pad),
            Vec2::splat(btn),
        );
        let picker_busy = self.file_dialog_open.load(Ordering::Acquire);
        let open_resp = ui.interact(
            open_rect,
            ui.make_persistent_id("vp_open_btn"),
            if picker_busy {
                Sense::hover()
            } else {
                Sense::click()
            },
        );
        set_hover_tooltip(&open_resp, "Open video file (or drag & drop onto viewport)");
        if !picker_busy && open_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let open_hover_t = ui.ctx().animate_bool_with_time_and_easing(
            open_resp.id,
            !picker_busy && open_resp.hovered(),
            0.12,
            egui::emath::easing::cubic_out,
        );
        if open_hover_t > 0.01 {
            ui.painter().circle_filled(
                open_rect.center(),
                open_rect.width() * 0.5,
                with_alpha(GLASS_BTN_HOVER, alpha * open_hover_t),
            );
        }
        let open_fg = if picker_busy {
            BTN_DISABLED_FG
        } else {
            TEXT_PRIMARY
        };
        paint_folder_icon(
            ui,
            open_rect.center(),
            icon_scale,
            with_alpha(open_fg, alpha),
        );
        if open_resp.clicked() && !picker_busy {
            self.spawn_file_picker();
        }

        let right_pill_w = pad * 2.0 + btn * 2.0 + bgap;
        let right_pill_rect = Rect::from_min_size(
            pos2(inner_right - right_pill_w, row1_y),
            Vec2::new(right_pill_w, pill_h),
        );
        paint_glass_pill(ui, right_pill_rect, alpha);

        let mute_rect = Rect::from_min_size(
            pos2(right_pill_rect.left() + pad, row1_y + pad),
            Vec2::splat(btn),
        );
        let knob_rect = Rect::from_min_size(
            pos2(mute_rect.right() + bgap, row1_y + pad),
            Vec2::splat(btn),
        );

        let muted = self.shared.params.video_mute.value();
        let mute_resp = ui.interact(
            mute_rect,
            ui.make_persistent_id("vp_mute_btn"),
            Sense::click(),
        );
        set_hover_tooltip(&mute_resp, if muted { "Unmute (Muted)" } else { "Mute" });
        if mute_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let mute_hover_t = ui.ctx().animate_bool_with_time_and_easing(
            mute_resp.id,
            mute_resp.hovered(),
            0.12,
            egui::emath::easing::cubic_out,
        );
        if mute_hover_t > 0.01 {
            ui.painter().circle_filled(
                mute_rect.center(),
                mute_rect.width() * 0.5,
                with_alpha(GLASS_BTN_HOVER, alpha * mute_hover_t),
            );
        }
        paint_mute_icon(ui, mute_rect.center(), icon_scale, muted, alpha);
        if mute_resp.clicked() {
            setter.begin_set_parameter(&self.shared.params.video_mute);
            setter.set_parameter(&self.shared.params.video_mute, !muted);
            setter.end_set_parameter(&self.shared.params.video_mute);
        }

        self.render_volume_knob(ui, knob_rect, muted, alpha, metrics, setter);

        // --- Row 2: Seek bar + draggable Start (#7ddc8a) / End (#ff7a7a) handles ---
        let track_outer = Rect::from_min_max(
            pos2(inner_left, seek_y),
            pos2(inner_right, seek_y + metrics.seek_row_h),
        );
        self.render_seek_bar(
            ui,
            track_outer,
            is_free_play,
            display_pos,
            eff_start,
            eff_end,
            duration_sec,
            alpha,
            dt,
            metrics,
        );

        // --- Row 3: [Set Start] | [Pause Stop | Playhead | Free-Play Loop] | [Set End] ---
        let (final_start, final_end) = self.resolve_effective_trim(duration_sec, is_free_play);
        let row3_center_y = row3_y + pill_h * 0.5;
        let center_font = FontId::monospace(metrics.time_font);
        let sample_time_w = ui
            .painter()
            .layout_no_wrap("88:88.888".to_owned(), center_font.clone(), ACCENT_ORANGE)
            .size()
            .x;
        let time_slot_w = sample_time_w + metrics.center_time_pad_x * 2.0;
        let center_pill_w = pad * 2.0 + btn * 4.0 + bgap * 4.0 + sep_w * 2.0 + time_slot_w;
        let center_pill_left =
            ((inner_left + inner_right) * 0.5 - center_pill_w * 0.5).max(inner_left);
        let center_pill_rect = Rect::from_min_size(
            pos2(center_pill_left, row3_y),
            Vec2::new(center_pill_w, pill_h),
        );
        paint_glass_pill(ui, center_pill_rect, alpha);

        let mut x = center_pill_rect.left() + pad;
        let btn_y = center_pill_rect.top() + pad;

        // 1. Play / Pause button
        let is_playing = interactive_free_play && self.shared.free_play_playing();
        let play_rect = Rect::from_min_size(pos2(x, btn_y), Vec2::splat(btn));
        let play_tip = if !is_free_play {
            "Controlled by DAW transport — enable Free-Play for manual playback"
        } else if duration_sec <= 0.0 {
            "Load a video file to play"
        } else if is_playing {
            "Pause (Space)"
        } else {
            "Play (Space)"
        };
        let play_resp = ui.interact(
            play_rect,
            ui.make_persistent_id("vp_play_btn"),
            if interactive_free_play {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        set_hover_tooltip(&play_resp, play_tip);
        if interactive_free_play && play_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let play_hover_t = ui.ctx().animate_bool_with_time_and_easing(
            play_resp.id,
            interactive_free_play && play_resp.hovered(),
            0.12,
            egui::emath::easing::cubic_out,
        );
        if play_hover_t > 0.01 {
            ui.painter().circle_filled(
                play_rect.center(),
                play_rect.width() * 0.5,
                with_alpha(GLASS_BTN_HOVER, alpha * play_hover_t),
            );
        }
        let play_fg = if interactive_free_play {
            TEXT_PRIMARY
        } else {
            BTN_DISABLED_FG
        };
        if is_playing {
            paint_pause_icon(
                ui,
                play_rect.center(),
                icon_scale,
                with_alpha(play_fg, alpha),
            );
        } else {
            paint_play_icon(
                ui,
                play_rect.center(),
                icon_scale,
                with_alpha(play_fg, alpha),
            );
        }
        if interactive_free_play && play_resp.clicked() {
            self.scrub_was_playing = false;
            self.shared
                .send_free_play_command(FreePlayCommand::SetPlaying(!is_playing));
        }
        x += btn + bgap;

        // 2. Stop button
        let stop_rect = Rect::from_min_size(pos2(x, btn_y), Vec2::splat(btn));
        let stop_tip = if interactive_free_play {
            "Stop (rewind to Start)"
        } else if !is_free_play {
            "Controlled by DAW transport — enable Free-Play for manual playback"
        } else {
            "Stop"
        };
        let stop_resp = ui.interact(
            stop_rect,
            ui.make_persistent_id("vp_stop_btn"),
            if interactive_free_play {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        set_hover_tooltip(&stop_resp, stop_tip);
        if interactive_free_play && stop_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let stop_hover_t = ui.ctx().animate_bool_with_time_and_easing(
            stop_resp.id,
            interactive_free_play && stop_resp.hovered(),
            0.12,
            egui::emath::easing::cubic_out,
        );
        if stop_hover_t > 0.01 {
            ui.painter().circle_filled(
                stop_rect.center(),
                stop_rect.width() * 0.5,
                with_alpha(GLASS_BTN_HOVER, alpha * stop_hover_t),
            );
        }
        let stop_fg = if interactive_free_play {
            TEXT_PRIMARY
        } else {
            BTN_DISABLED_FG
        };
        paint_stop_icon(
            ui,
            stop_rect.center(),
            icon_scale,
            with_alpha(stop_fg, alpha),
        );
        if interactive_free_play && stop_resp.clicked() {
            self.scrubbing = false;
            self.scrub_was_playing = false;
            self.free_play_scrub_sec = final_start;
            self.last_sent_scrub_sec = final_start;
            self.shared.send_free_play_command(FreePlayCommand::Stop);
        }
        x += btn + bgap;

        // Separator 1
        paint_pill_separator(
            ui,
            x + metrics.sep_margin,
            center_pill_rect.center().y,
            metrics.sep_h,
            alpha,
        );
        x += sep_w;

        // 3. Playhead Timestamp inside center pill
        let center_str = format_time_ms(display_pos);
        let center_color = if duration_sec > 0.0 {
            ACCENT_ORANGE
        } else {
            TEXT_MUTED
        };
        ui.painter().text(
            pos2(x + time_slot_w * 0.5, row3_center_y),
            Align2::CENTER_CENTER,
            &center_str,
            center_font,
            with_alpha(center_color, alpha),
        );
        x += time_slot_w;

        // Separator 2
        paint_pill_separator(
            ui,
            x + metrics.sep_margin,
            center_pill_rect.center().y,
            metrics.sep_h,
            alpha,
        );
        x += sep_w + bgap;

        // 4. Free-Play toggle button
        let fp_rect = Rect::from_min_size(pos2(x, btn_y), Vec2::splat(btn));
        let fp_tip = if is_free_play {
            "Free-Play (on) — click to lock to DAW Sync"
        } else {
            "Free-Play (off) — DAW Sync active; click to enable manual playback"
        };
        let fp_resp = ui.interact(
            fp_rect,
            ui.make_persistent_id("vp_freeplay_btn"),
            Sense::click(),
        );
        set_hover_tooltip(&fp_resp, fp_tip);
        if fp_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let fp_hover_t = ui.ctx().animate_bool_with_time_and_easing(
            fp_resp.id,
            fp_resp.hovered(),
            0.12,
            egui::emath::easing::cubic_out,
        );
        if fp_hover_t > 0.01 {
            ui.painter().circle_filled(
                fp_rect.center(),
                fp_rect.width() * 0.5,
                with_alpha(GLASS_BTN_HOVER, alpha * fp_hover_t),
            );
        }
        let fp_active_t = ui.ctx().animate_bool_with_time_and_easing(
            fp_resp.id.with("active"),
            is_free_play,
            0.16,
            egui::emath::easing::cubic_out,
        );
        let fp_fg = lerp_color_rgb(TEXT_SECONDARY, TOGGLE_ON_FG, fp_active_t);
        if fp_active_t > 0.01 {
            paint_soft_glow(
                ui,
                fp_rect.center(),
                btn * 0.34,
                TOGGLE_ON_FG,
                alpha * fp_active_t,
            );
        }
        paint_freeplay_icon(ui, fp_rect.center(), icon_scale, with_alpha(fp_fg, alpha));
        if fp_active_t > 0.01 {
            paint_active_btn_dot(
                ui,
                fp_rect,
                btn,
                with_alpha(TOGGLE_ON_FG, alpha * fp_active_t),
            );
        }
        if fp_resp.clicked() {
            let next = if is_free_play {
                PlaybackModeParam::DawSync
            } else {
                PlaybackModeParam::FreePlay
            };
            setter.begin_set_parameter(&self.shared.params.mode);
            setter.set_parameter(&self.shared.params.mode, next);
            setter.end_set_parameter(&self.shared.params.mode);
        }
        x += btn + bgap;

        // 5. Loop toggle button
        let loop_rect = Rect::from_min_size(pos2(x, btn_y), Vec2::splat(btn));
        let loop_enabled = self.shared.params.free_play_loop.value();
        let loop_tip = if loop_enabled {
            "Loop (on)"
        } else {
            "Loop (off)"
        };
        let loop_resp = ui.interact(
            loop_rect,
            ui.make_persistent_id("vp_loop_btn"),
            Sense::click(),
        );
        set_hover_tooltip(&loop_resp, loop_tip);
        if loop_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let loop_hover_t = ui.ctx().animate_bool_with_time_and_easing(
            loop_resp.id,
            loop_resp.hovered(),
            0.12,
            egui::emath::easing::cubic_out,
        );
        if loop_hover_t > 0.01 {
            ui.painter().circle_filled(
                loop_rect.center(),
                loop_rect.width() * 0.5,
                with_alpha(GLASS_BTN_HOVER, alpha * loop_hover_t),
            );
        }
        let loop_active_t = ui.ctx().animate_bool_with_time_and_easing(
            loop_resp.id.with("active"),
            loop_enabled,
            0.16,
            egui::emath::easing::cubic_out,
        );
        let loop_fg = lerp_color_rgb(TEXT_SECONDARY, TOGGLE_ON_FG, loop_active_t);
        if loop_active_t > 0.01 {
            paint_soft_glow(
                ui,
                loop_rect.center(),
                btn * 0.34,
                TOGGLE_ON_FG,
                alpha * loop_active_t,
            );
        }
        paint_loop_icon(
            ui,
            loop_rect.center(),
            icon_scale,
            with_alpha(loop_fg, alpha),
        );
        if loop_active_t > 0.01 {
            paint_active_btn_dot(
                ui,
                loop_rect,
                btn,
                with_alpha(TOGGLE_ON_FG, alpha * loop_active_t),
            );
        }
        if loop_resp.clicked() {
            setter.begin_set_parameter(&self.shared.params.free_play_loop);
            setter.set_parameter(&self.shared.params.free_play_loop, !loop_enabled);
            setter.end_set_parameter(&self.shared.params.free_play_loop);
        }

        // 6. Optional left/right Trim Start & End buttons alongside the center pill.
        let available_side_w = ((inner_right - inner_left) - center_pill_w) * 0.5 - 8.0;
        if metrics.show_side_buttons && available_side_w >= 26.0 {
            let start_str = format_time_ms(final_start);
            let end_str = if duration_sec > 0.0 {
                format_time_ms(final_end)
            } else {
                "--:--.---".to_string()
            };
            let side_font = FontId::monospace(metrics.time_font);
            let side_sample_w = ui
                .painter()
                .layout_no_wrap("88:88.888".to_owned(), side_font.clone(), TRIM_START_BTN)
                .size()
                .x;
            let show_side_text =
                metrics.show_side_times && side_sample_w + 30.0 <= available_side_w;
            let side_btn_w = if show_side_text {
                (side_sample_w + 30.0).min(available_side_w)
            } else {
                26.0_f32.min(available_side_w)
            };
            let tb_icon_scale = metrics.icon_scale();

            let start_btn_rect =
                Rect::from_min_size(pos2(inner_left, row3_y), Vec2::new(side_btn_w, pill_h));
            let end_btn_rect = Rect::from_min_size(
                pos2(inner_right - side_btn_w, row3_y),
                Vec2::new(side_btn_w, pill_h),
            );

            let start_tip = if interactive_free_play {
                format!(
                    "Set current position as start time ({start_str} · right/double-click to reset)"
                )
            } else if !is_free_play && duration_sec > 0.0 {
                format!("Start {start_str} (switch to Free-Play to trim)")
            } else {
                "Set current position as start time".to_string()
            };
            let start_resp = ui.interact(
                start_btn_rect,
                ui.make_persistent_id("vp_trim_start_btn"),
                if interactive_free_play {
                    Sense::click()
                } else {
                    Sense::hover()
                },
            );
            set_hover_tooltip(&start_resp, start_tip);
            if interactive_free_play && start_resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            let start_hover_t = ui.ctx().animate_bool_with_time_and_easing(
                start_resp.id,
                interactive_free_play && start_resp.hovered(),
                0.12,
                egui::emath::easing::cubic_out,
            );
            let start_fg = if interactive_free_play {
                lerp_color_rgb(
                    TRIM_START_BTN,
                    hover_brighten(TRIM_START_BTN, true),
                    start_hover_t,
                )
            } else {
                TEXT_MUTED
            };
            let start_icon_x = if show_side_text {
                start_btn_rect.left() + 10.5
            } else {
                start_btn_rect.center().x
            };
            paint_trim_start_icon(
                ui,
                pos2(start_icon_x, row3_center_y),
                tb_icon_scale,
                with_alpha(start_fg, alpha),
            );
            if show_side_text {
                ui.painter().text(
                    pos2(start_icon_x + 15.0, row3_center_y),
                    Align2::LEFT_CENTER,
                    &start_str,
                    side_font.clone(),
                    with_alpha(start_fg, alpha),
                );
            }
            if interactive_free_play {
                if start_resp.double_clicked() || start_resp.secondary_clicked() {
                    self.reset_trim_start(duration_sec);
                } else if start_resp.clicked() {
                    self.commit_trim_start(display_pos, final_end, duration_sec);
                }
            }

            let end_tip = if interactive_free_play {
                format!(
                    "Set current position as end time ({end_str} · right/double-click to reset)"
                )
            } else if !is_free_play && duration_sec > 0.0 {
                format!("End {end_str} (switch to Free-Play to trim)")
            } else {
                "Set current position as end time".to_string()
            };
            let end_resp = ui.interact(
                end_btn_rect,
                ui.make_persistent_id("vp_trim_end_btn"),
                if interactive_free_play {
                    Sense::click()
                } else {
                    Sense::hover()
                },
            );
            set_hover_tooltip(&end_resp, end_tip);
            if interactive_free_play && end_resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            let end_hover_t = ui.ctx().animate_bool_with_time_and_easing(
                end_resp.id,
                interactive_free_play && end_resp.hovered(),
                0.12,
                egui::emath::easing::cubic_out,
            );
            let end_fg = if interactive_free_play {
                lerp_color_rgb(
                    TRIM_END_BTN,
                    hover_brighten(TRIM_END_BTN, true),
                    end_hover_t,
                )
            } else {
                TEXT_MUTED
            };
            let end_icon_x = if show_side_text {
                end_btn_rect.right() - 10.5
            } else {
                end_btn_rect.center().x
            };
            paint_trim_end_icon(
                ui,
                pos2(end_icon_x, row3_center_y),
                tb_icon_scale,
                with_alpha(end_fg, alpha),
            );
            if show_side_text {
                ui.painter().text(
                    pos2(end_icon_x - 15.0, row3_center_y),
                    Align2::RIGHT_CENTER,
                    &end_str,
                    side_font,
                    with_alpha(end_fg, alpha),
                );
            }
            if interactive_free_play {
                if end_resp.double_clicked() || end_resp.secondary_clicked() {
                    self.reset_trim_end(duration_sec);
                } else if end_resp.clicked() {
                    self.commit_trim_end(display_pos, final_start, duration_sec);
                }
            }
        }
    }

    fn resolve_effective_trim(&mut self, duration_sec: f64, is_free_play: bool) -> (f64, f64) {
        if duration_sec <= 0.0 || !is_free_play {
            self.trim_drag = None;
            return (0.0, duration_sec.max(0.0));
        }
        match self.trim_drag {
            Some(TrimDragHandle::Start) => {
                let end = self
                    .shared
                    .free_play_end_sec(duration_sec)
                    .clamp(0.0, duration_sec);
                let max_start = (end - MIN_TRIM_SPAN_SEC).max(0.0);
                (self.trim_start_preview_sec.clamp(0.0, max_start), end)
            }
            Some(TrimDragHandle::End) => {
                let start = self.shared.free_play_start_sec().clamp(0.0, duration_sec);
                let min_end = (start + MIN_TRIM_SPAN_SEC).min(duration_sec);
                let end = self
                    .trim_end_preview_sec
                    .unwrap_or(duration_sec)
                    .clamp(min_end, duration_sec);
                (start, end)
            }
            None => {
                let start = self.shared.free_play_start_sec().clamp(0.0, duration_sec);
                let end = self
                    .shared
                    .free_play_end_sec(duration_sec)
                    .clamp(start, duration_sec);
                self.trim_start_preview_sec = start;
                self.trim_end_preview_sec = (end + 1e-6 < duration_sec).then_some(end);
                (start, end)
            }
        }
    }

    fn commit_trim_start(&mut self, target_sec: f64, eff_end: f64, duration_sec: f64) {
        let max_start = (eff_end - MIN_TRIM_SPAN_SEC).max(0.0);
        let start = target_sec.clamp(0.0, max_start);
        self.trim_start_preview_sec = start;
        let explicit_end = (eff_end + 1e-6 < duration_sec).then_some(eff_end);
        self.shared.update_free_play_trim(
            FreePlayCommand::SetStart(Seconds::clamped(start)),
            start,
            explicit_end,
        );
    }

    fn commit_trim_end(&mut self, target_sec: f64, eff_start: f64, duration_sec: f64) {
        let min_end = (eff_start + MIN_TRIM_SPAN_SEC).min(duration_sec);
        let end = target_sec.clamp(min_end, duration_sec);
        let explicit_end = (end + 1e-6 < duration_sec).then_some(end);
        self.trim_end_preview_sec = explicit_end;
        if explicit_end.is_some() {
            self.shared.update_free_play_trim(
                FreePlayCommand::SetEnd(Seconds::clamped(end)),
                eff_start,
                explicit_end,
            );
        } else {
            self.shared
                .update_free_play_trim(FreePlayCommand::ResetEnd, eff_start, None);
        }
    }

    fn reset_trim_start(&mut self, duration_sec: f64) {
        self.trim_start_preview_sec = 0.0;
        let eff_end = self.shared.free_play_end_sec(duration_sec);
        let explicit_end = (eff_end + 1e-6 < duration_sec).then_some(eff_end);
        self.shared
            .update_free_play_trim(FreePlayCommand::ResetStart, 0.0, explicit_end);
    }

    fn reset_trim_end(&mut self, duration_sec: f64) {
        self.trim_end_preview_sec = None;
        let eff_start = self.shared.free_play_start_sec().clamp(0.0, duration_sec);
        self.shared
            .update_free_play_trim(FreePlayCommand::ResetEnd, eff_start, None);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_seek_bar(
        &mut self,
        ui: &mut Ui,
        track_outer: Rect,
        is_free_play: bool,
        display_pos: f64,
        trim_start: f64,
        trim_end: f64,
        duration_sec: f64,
        alpha: f32,
        dt: f32,
        metrics: &ControlMetrics,
    ) {
        let interactive = is_free_play && duration_sec > 0.0;
        let resp = ui.interact(
            track_outer,
            ui.make_persistent_id("vp_seek_bar"),
            Sense::click_and_drag(),
        );

        let thumb_base = if metrics.btn >= 28.0 {
            5.5_f32
        } else {
            4.5_f32
        };
        let hover_active =
            duration_sec > 0.0 && (resp.hovered() || self.scrubbing || self.trim_drag.is_some());
        let hover_target = if hover_active { 1.0_f32 } else { 0.0_f32 };
        if step_exp_smooth(&mut self.seek_hover_t, hover_target, SEEK_HOVER_SPEED, dt) {
            ui.ctx().request_repaint();
        }
        let rail_half_h = 2.0_f32;
        let rail_left = track_outer.left() + thumb_base;
        let rail_right = (track_outer.right() - thumb_base).max(rail_left + 1.0);
        let rail_width = rail_right - rail_left;
        let center_y = track_outer.center().y;

        let frac_for = |sec: f64| -> f32 {
            if duration_sec > 0.0 {
                (sec / duration_sec).clamp(0.0, 1.0) as f32
            } else {
                0.0
            }
        };
        let start_x_cur = rail_left + rail_width * frac_for(trim_start);
        let end_x_cur = rail_left + rail_width * frac_for(trim_end);
        let thumb_x_cur = rail_left + rail_width * frac_for(display_pos);

        let pick_trim_target = |px: f32| -> Option<TrimDragHandle> {
            let hit_tol = 9.0_f32;
            let d_thumb = (px - thumb_x_cur).abs();
            let d_start = (px - start_x_cur).abs();
            let d_end = (px - end_x_cur).abs();
            if d_start <= hit_tol && d_start < d_thumb && d_start <= d_end {
                Some(TrimDragHandle::Start)
            } else if d_end <= hit_tol && d_end < d_thumb && d_end < d_start {
                Some(TrimDragHandle::End)
            } else {
                None
            }
        };

        let mut hover_handle = None;
        if interactive {
            hover_handle = resp
                .hover_pos()
                .filter(|_| self.trim_drag.is_none() && !self.scrubbing)
                .and_then(|p| pick_trim_target(p.x));

            if self.trim_drag.is_some() || hover_handle.is_some() {
                ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
            } else if resp.hovered() || self.scrubbing {
                ui.ctx().set_cursor_icon(if self.scrubbing {
                    CursorIcon::Grabbing
                } else {
                    CursorIcon::PointingHand
                });
            }

            if (resp.double_clicked() || resp.secondary_clicked())
                && let Some(pointer) = resp.interact_pointer_pos()
            {
                match pick_trim_target(pointer.x) {
                    Some(TrimDragHandle::Start) => self.reset_trim_start(duration_sec),
                    Some(TrimDragHandle::End) => self.reset_trim_end(duration_sec),
                    None => {}
                }
            } else {
                if resp.drag_started()
                    && let Some(pointer) = resp.interact_pointer_pos()
                {
                    if let Some(handle) = pick_trim_target(pointer.x) {
                        self.trim_drag = Some(handle);
                        self.scrubbing = false;
                        self.last_sent_trim_sec = match handle {
                            TrimDragHandle::Start => trim_start,
                            TrimDragHandle::End => trim_end,
                        };
                    } else {
                        self.trim_drag = None;
                        self.scrubbing = true;
                        self.scrub_was_playing = self.shared.free_play_playing();
                        if self.scrub_was_playing {
                            self.shared
                                .send_free_play_command(FreePlayCommand::SetPlaying(false));
                        }
                    }
                }

                if (resp.clicked() || resp.dragged())
                    && !resp.secondary_clicked()
                    && let Some(pointer) = resp.interact_pointer_pos()
                {
                    let pct = ((pointer.x - rail_left) / rail_width).clamp(0.0, 1.0);
                    let target_sec = f64::from(pct) * duration_sec;
                    match self.trim_drag {
                        Some(TrimDragHandle::Start) => {
                            let clamped =
                                target_sec.clamp(0.0, (trim_end - MIN_TRIM_SPAN_SEC).max(0.0));
                            self.trim_start_preview_sec = clamped;
                            if (clamped - self.last_sent_trim_sec).abs() >= SCRUB_SEEK_MIN_STEP_SEC
                            {
                                self.last_sent_trim_sec = clamped;
                                self.commit_trim_start(clamped, trim_end, duration_sec);
                            }
                        }
                        Some(TrimDragHandle::End) => {
                            let min_end = (trim_start + MIN_TRIM_SPAN_SEC).min(duration_sec);
                            let clamped = target_sec.clamp(min_end, duration_sec);
                            self.trim_end_preview_sec =
                                (clamped + 1e-6 < duration_sec).then_some(clamped);
                            if (clamped - self.last_sent_trim_sec).abs() >= SCRUB_SEEK_MIN_STEP_SEC
                            {
                                self.last_sent_trim_sec = clamped;
                                self.commit_trim_end(clamped, trim_start, duration_sec);
                            }
                        }
                        None => {
                            self.free_play_scrub_sec = target_sec;
                            self.scrubbing = resp.dragged();
                            let now = Instant::now();
                            let interval_ok = self
                                .last_scrub_sent_at
                                .is_none_or(|t| now.duration_since(t) >= SCRUB_SEND_MIN_INTERVAL);
                            if resp.clicked()
                                || (interval_ok
                                    && (target_sec - self.last_sent_scrub_sec).abs()
                                        >= SCRUB_SEEK_MIN_STEP_SEC)
                            {
                                self.last_sent_scrub_sec = target_sec;
                                self.last_scrub_sent_at = Some(now);
                                self.shared.send_free_play_command(FreePlayCommand::Seek(
                                    Seconds::clamped(target_sec),
                                ));
                            }
                        }
                    }
                }

                if resp.drag_stopped() {
                    match self.trim_drag.take() {
                        Some(TrimDragHandle::Start) => {
                            let s = self.trim_start_preview_sec;
                            self.commit_trim_start(s, trim_end, duration_sec);
                        }
                        Some(TrimDragHandle::End) => {
                            let e = self.trim_end_preview_sec.unwrap_or(duration_sec);
                            self.commit_trim_end(e, trim_start, duration_sec);
                        }
                        None if self.scrubbing => {
                            self.scrubbing = false;
                            let target_sec = self.free_play_scrub_sec.clamp(0.0, duration_sec);
                            self.last_sent_scrub_sec = target_sec;
                            self.last_scrub_sent_at = Some(Instant::now());
                            self.shared.send_free_play_command(FreePlayCommand::Seek(
                                Seconds::clamped(target_sec),
                            ));
                            if self.scrub_was_playing {
                                self.scrub_was_playing = false;
                                self.shared
                                    .send_free_play_command(FreePlayCommand::SetPlaying(true));
                            }
                        }
                        None => {}
                    }
                }
            }

            if hover_handle.is_some() {
                set_hover_tooltip(
                    &resp,
                    "Drag Start/End marker (right-click or double-click to reset)",
                );
            } else if !metrics.show_side_times {
                set_hover_tooltip(
                    &resp,
                    format!(
                        "{}  ({} – {})",
                        format_time_ms(display_pos),
                        format_time_ms(trim_start),
                        format_time_ms(trim_end)
                    ),
                );
            }
        } else if !is_free_play && duration_sec > 0.0 {
            set_hover_tooltip(
                &resp,
                "Timeline follows DAW transport — enable Free-Play to scrub or trim",
            );
        }

        let (draw_start, draw_end) = self.resolve_effective_trim(duration_sec, is_free_play);
        let live_pos = if interactive && self.scrubbing {
            self.free_play_scrub_sec.clamp(0.0, duration_sec)
        } else {
            display_pos
        };
        let start_x = rail_left + rail_width * frac_for(draw_start);
        let end_x = rail_left + rail_width * frac_for(draw_end);
        let thumb_x = rail_left + rail_width * frac_for(live_pos);

        let painter = ui.painter();
        let rail_rect = Rect::from_min_max(
            pos2(rail_left, center_y - rail_half_h),
            pos2(rail_right, center_y + rail_half_h),
        );
        painter.rect_filled(
            rail_rect,
            CornerRadius::same(2),
            with_alpha(SEEK_RAIL_BG, alpha),
        );

        if duration_sec > 0.0 && end_x > start_x {
            let trim_rect = Rect::from_min_max(
                pos2(start_x, center_y - rail_half_h),
                pos2(end_x, center_y + rail_half_h),
            );
            painter.rect_filled(
                trim_rect,
                CornerRadius::ZERO,
                with_alpha(SEEK_TRIM_BG, alpha),
            );
        }

        if duration_sec > 0.0 {
            let played_end = thumb_x.clamp(start_x, end_x);
            if played_end > start_x {
                let fill_rect = Rect::from_min_max(
                    pos2(start_x, center_y - rail_half_h),
                    pos2(played_end, center_y + rail_half_h),
                );
                painter.rect_filled(
                    fill_rect,
                    CornerRadius::ZERO,
                    with_alpha(ACCENT_ORANGE, alpha),
                );
            }
        }

        if is_free_play && duration_sec > 0.0 {
            let marker_h = if metrics.btn >= 28.0 { 13.0 } else { 11.0 };
            for (mx, base_col, active_handle) in [
                (
                    start_x,
                    TRIM_START_MARKER,
                    self.trim_drag == Some(TrimDragHandle::Start)
                        || hover_handle == Some(TrimDragHandle::Start),
                ),
                (
                    end_x,
                    TRIM_END_MARKER,
                    self.trim_drag == Some(TrimDragHandle::End)
                        || hover_handle == Some(TrimDragHandle::End),
                ),
            ] {
                let marker_color = hover_brighten(base_col, active_handle);
                let marker_rect = Rect::from_center_size(
                    pos2(mx, center_y),
                    Vec2::new(if active_handle { 4.0 } else { 3.0 }, marker_h),
                );
                painter.rect_filled(
                    marker_rect,
                    CornerRadius::same(2),
                    with_alpha(marker_color, alpha),
                );
            }
        }

        let seek_hover_eased = ease_out_cubic(self.seek_hover_t);
        let thumb_radius = thumb_base * (1.0 + 0.3 * seek_hover_eased);
        let thumb_color = if duration_sec > 0.0 {
            if interactive {
                lerp_color_rgb(
                    ACCENT_ORANGE,
                    hover_brighten(ACCENT_ORANGE, true),
                    seek_hover_eased,
                )
            } else {
                ACCENT_ORANGE
            }
        } else {
            BTN_DISABLED_FG
        };
        painter.circle_filled(
            pos2(thumb_x, center_y),
            thumb_radius,
            with_alpha(thumb_color, alpha),
        );
    }

    fn render_volume_knob(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        muted: bool,
        alpha: f32,
        metrics: &ControlMetrics,
        setter: &ParamSetter<'_>,
    ) {
        let param = &self.shared.params.video_gain_db;
        let resp = ui.interact(
            rect,
            ui.make_persistent_id("vp_volume_knob"),
            Sense::click_and_drag(),
        );

        let mut norm = param.modulated_normalized_value().clamp(0.0, 1.0);
        let mut scrolled = false;
        let modifiers = ui.input(|i| i.modifiers);
        if resp.double_clicked() || (resp.clicked() && modifiers.command) {
            setter.begin_set_parameter(param);
            setter.set_parameter(param, param.default_plain_value());
            setter.end_set_parameter(param);
            norm = param.modulated_normalized_value().clamp(0.0, 1.0);
        } else {
            if resp.drag_started() {
                setter.begin_set_parameter(param);
                self.knob_dragging = true;
            }
            if resp.dragged() && self.knob_dragging {
                let sensitivity = if modifiers.shift { 0.0012 } else { 0.005 };
                let delta = -resp.drag_delta().y * sensitivity;
                if delta.abs() > 0.0 {
                    let next = (norm + delta).clamp(0.0, 1.0);
                    setter.set_parameter_normalized(param, next);
                    norm = next;
                }
            }
            if resp.drag_stopped() && self.knob_dragging {
                setter.end_set_parameter(param);
                self.knob_dragging = false;
            }
            if resp.hovered() && !self.knob_dragging {
                let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
                if scroll_y.abs() > 0.0 {
                    let step = scroll_y * 0.0015;
                    let next = (norm + step).clamp(0.0, 1.0);
                    setter.begin_set_parameter(param);
                    setter.set_parameter_normalized(param, next);
                    setter.end_set_parameter(param);
                    norm = next;
                    scrolled = true;
                }
            }
        }

        if self.knob_dragging || scrolled {
            let active_tip = if muted {
                format!("{param} (Muted)")
            } else {
                format!("{param}")
            };
            set_tooltip(&resp, &active_tip, true);
        } else {
            let hover_tip = if muted {
                format!("Volume {param} (Muted)")
            } else {
                format!("Volume {param}")
            };
            set_tooltip(&resp, &hover_tip, false);
        }

        if resp.hovered() || self.knob_dragging {
            ui.ctx().set_cursor_icon(if self.knob_dragging {
                CursorIcon::ResizeVertical
            } else {
                CursorIcon::PointingHand
            });
        }
        let knob_hover_t = ui.ctx().animate_bool_with_time_and_easing(
            resp.id,
            resp.hovered() || self.knob_dragging,
            0.12,
            egui::emath::easing::cubic_out,
        );
        if knob_hover_t > 0.01 {
            ui.painter().circle_filled(
                rect.center(),
                rect.width() * 0.5,
                with_alpha(GLASS_BTN_HOVER, alpha * knob_hover_t),
            );
        }

        let c = rect.center();
        let arc_r = metrics.knob_arc_r;
        let arc_stroke = metrics.knob_stroke;
        let start_angle = 0.75 * PI; // 135 deg (bottom-left)
        let sweep = 1.5 * PI; // 270 deg clockwise
        let value_angle = start_angle + norm * sweep;

        paint_arc(
            ui,
            c,
            arc_r,
            start_angle,
            start_angle + sweep,
            24,
            Stroke::new(arc_stroke, with_alpha(SEEK_RAIL_BG, alpha)),
        );
        if norm > 0.005 {
            let active_col = if muted {
                BTN_DISABLED_FG
            } else {
                volume_arc_color(norm)
            };
            let segs = ((norm * 28.0).ceil() as usize).max(2);
            paint_arc(
                ui,
                c,
                arc_r,
                start_angle,
                value_angle,
                segs,
                Stroke::new(arc_stroke, with_alpha(active_col, alpha)),
            );
        }
    }
}

impl NiceEguiApp for VideoPlayerApp {
    fn build(
        &mut self,
        egui_ctx: egui::Context,
        nice_gui_ctx: GuiContext,
        frame: &mut Frame,
    ) -> Result<(), HandlerError> {
        egui_ctx.set_theme(egui::Theme::Dark);
        egui_ctx.all_styles_mut(|style| {
            let mut visuals = egui::Visuals::dark();
            visuals.panel_fill = BG_CANVAS;
            visuals.window_fill = TOOLTIP_BG;
            visuals.window_stroke = Stroke::NONE;
            visuals.window_corner_radius = CornerRadius::same(4);
            visuals.menu_corner_radius = CornerRadius::same(4);
            visuals.popup_shadow = egui::Shadow {
                offset: [0, 2],
                blur: 8,
                spread: 0,
                color: Color32::from_black_alpha(96),
            };
            style.visuals = visuals;
            style.spacing.menu_margin = egui::Margin::symmetric(6, 3);
        });
        frame.set_clear_color(egui::Rgba::from_rgb(0.125, 0.149, 0.169));

        if self.frame_rx.is_none() {
            self.frame_rx = self.shared.take_pending_frame_rx();
        }
        self.drop_target = None;
        let render_state = frame.wgpu_render_state();
        let presenter = GpuVideoPresenter::new(render_state);
        self.shared
            .send_media_command(MediaCommand::SetMaxGpuTextureDim(
                presenter.max_texture_dim(),
            ));
        self.gpu_video = Some(presenter);
        self.egui_ctx = None;
        self.gui_context = None;
        self.last_viewport_hint = (0, 0);
        self.pending_viewport_hint = None;
        self.knob_dragging = false;
        self.scrubbing = false;
        self.scrub_was_playing = false;
        self.last_scrub_sent_at = None;
        self.cached_status_gen = u64::MAX;
        self.trim_drag = None;
        self.top_overlay_alpha = 1.0;
        self.bottom_overlay_alpha = 1.0;
        self.top_last_active_at = None;
        self.bottom_last_active_at = None;
        self.seek_hover_t = 0.0;
        self.last_overlay_tick = None;
        self.applied_size_restore_gen = self.shared.params.editor_size.restore_gen();
        let (w, h) = self.shared.params.editor_size.get();
        self.initial_logical_size = Vec2::new(w, h);
        // Reconcile parent vs child client dimensions on every editor open so high-DPI hosts
        // that open at unscaled `getSize()` neither clip the UI nor leave child > parent.
        self.host_size_sync = HostSizeSync::CheckParent;
        self.resize_start_size = None;

        self.egui_ctx = Some(egui_ctx);
        self.gui_context = Some(nice_gui_ctx);
        self.shared.sync_persisted_video_if_needed();

        if let Ok(handle) = frame.baseview_window().window_handle() {
            let shared = Arc::clone(&self.shared);
            self.drop_target = Some(DropTargetGuard::attach(
                handle.as_raw(),
                Arc::new(move |path| {
                    shared.load_video_file(path);
                }),
            ));
        }

        Ok(())
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut Frame) {
        let size_gen = self.shared.params.editor_size.restore_gen();
        if size_gen != self.applied_size_restore_gen {
            self.applied_size_restore_gen = size_gen;
            self.host_size_sync = HostSizeSync::VerifyParentFit {
                remaining_checks: 3,
            };
            let (w, h) = self.shared.params.editor_size.get();
            self.initial_logical_size = Vec2::new(w, h);
            ui.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(w, h)));
        } else {
            self.sync_host_window_size(ui, frame);
        }

        self.refresh_cached_status();
        self.handle_keyboard(ui, frame);

        self.pull_and_upload_frame(frame);

        // Keep `CentralPanel::default()` outer margin seamlessly matching the canvas.
        let has_video_tex = self
            .gpu_video
            .as_ref()
            .and_then(GpuVideoPresenter::current_texture)
            .is_some();
        let panel_bg = if has_video_tex { BG_VIDEO } else { BG_CANVAS };
        ui.style_mut().visuals.panel_fill = panel_bg;

        if self.shared.playback_target.is_playing() {
            let interval = if self.bottom_overlay_alpha > 0.01 {
                PLAYHEAD_REFRESH_INTERVAL
            } else {
                PLAYHEAD_MINI_REFRESH_INTERVAL
            };
            ui.ctx().request_repaint_after(interval);
        }

        let Some(gui_ctx) = self.gui_context.clone() else {
            return;
        };
        let setter = gui_ctx.param_setter();

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(panel_bg))
            .show(ui, |ui| {
                let root_rect = ui.clip_rect();
                let metrics = ControlMetrics::for_size(root_rect.width(), root_rect.height());
                let dt = self.update_overlay_alpha(ui, root_rect, &metrics);
                self.render_video_canvas(ui, root_rect, &metrics);
                self.render_top_overlay(ui, root_rect, &metrics);
                self.render_bottom_overlay(ui, root_rect, &metrics, dt, &setter);
                handle_invisible_resize_corner(ui, root_rect, &mut self.resize_start_size);
            });
    }

    fn resized(&mut self, new_size: WindowSize) {
        if matches!(self.host_size_sync, HostSizeSync::Idle) {
            self.shared.params.editor_size.set_local(
                new_size.logical.width as f32,
                new_size.logical.height as f32,
            );
        }
    }

    fn editor_closed(&mut self) {
        self.end_knob_drag_if_active();
        if let Some(rx) = self.frame_rx.take() {
            self.shared.return_frame_rx(rx);
        }
        self.drop_target = None;
        self.gpu_video = None;
        self.egui_ctx = None;
        self.gui_context = None;
        self.pending_viewport_hint = None;
        self.knob_dragging = false;
        self.scrubbing = false;
        self.scrub_was_playing = false;
        self.last_scrub_sent_at = None;
        self.trim_drag = None;
        self.host_size_sync = HostSizeSync::Idle;
        self.resize_start_size = None;
    }
}

impl Drop for VideoPlayerApp {
    fn drop(&mut self) {
        self.end_knob_drag_if_active();
        if let Some(rx) = self.frame_rx.take() {
            self.shared.return_frame_rx(rx);
        }
    }
}

fn set_hover_tooltip(resp: &egui::Response, text: impl AsRef<str>) {
    set_tooltip(resp, text.as_ref(), false);
}

fn set_tooltip(resp: &egui::Response, text: &str, force_open: bool) {
    if force_open {
        egui::Tooltip::for_widget(resp).show(|ui| paint_tooltip_content(ui, text));
    } else {
        resp.clone()
            .on_hover_ui(|ui| paint_tooltip_content(ui, text));
    }
}

fn paint_tooltip_content(ui: &mut Ui, text: &str) {
    ui.set_max_width(ui.spacing().tooltip_width);
    ui.add(Label::new(RichText::new(text).size(11.0).color(TEXT_PRIMARY)).extend());
}

fn handle_invisible_resize_corner(
    ui: &mut Ui,
    root_rect: Rect,
    resize_start_size: &mut Option<Vec2>,
) {
    let corner_size = Vec2::splat(ui.visuals().resize_corner_size.max(12.0));
    let corner_rect = Rect::from_min_size(root_rect.max - corner_size, corner_size);
    let corner_id = ui.make_persistent_id("frameline_resize_corner");
    let corner_resp = ui.interact(corner_rect, corner_id, Sense::drag());

    if corner_resp.hovered() || corner_resp.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::ResizeNwSe);
    }

    if corner_resp.dragged()
        && let Some(total_drag_delta) = corner_resp.total_drag_delta()
    {
        let start_size = *resize_start_size.get_or_insert_with(|| root_rect.max.to_vec2());
        let desired_size = (start_size + total_drag_delta).clamp(
            Vec2::new(MIN_EDITOR_WIDTH, MIN_EDITOR_HEIGHT),
            Vec2::new(MAX_EDITOR_WIDTH, MAX_EDITOR_HEIGHT),
        );
        ui.send_viewport_cmd(egui::ViewportCommand::InnerSize(desired_size));
    } else if corner_resp.drag_stopped() {
        *resize_start_size = None;
    }
}

fn lerp_color_rgb(c0: Color32, c1: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix =
        |a: u8, b: u8| -> u8 { (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8 };
    Color32::from_rgb(
        mix(c0.r(), c1.r()),
        mix(c0.g(), c1.g()),
        mix(c0.b(), c1.b()),
    )
}

fn volume_arc_color(norm: f32) -> Color32 {
    let n = norm.clamp(0.0, 1.0);
    for pair in VOLUME_COLOR_STOPS.windows(2) {
        let (p0, c0) = pair[0];
        let (p1, c1) = pair[1];
        if n <= p1 {
            let span = (p1 - p0).max(f32::EPSILON);
            return lerp_color_rgb(c0, c1, (n - p0) / span);
        }
    }
    KNOB_RED
}

#[inline]
fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

fn step_exp_smooth(current: &mut f32, target: f32, speed: f32, dt: f32) -> bool {
    let diff = target - *current;
    if diff.abs() <= 0.002 {
        *current = target;
        false
    } else {
        let factor = 1.0 - (-speed * dt.max(0.0)).exp();
        *current += diff * factor;
        if (target - *current).abs() <= 0.002 {
            *current = target;
            false
        } else {
            true
        }
    }
}

fn step_zone_overlay(
    alpha: &mut f32,
    last_active_at: &mut Option<Instant>,
    active: bool,
    now: Instant,
    dt: f32,
) -> Option<Duration> {
    if active {
        *last_active_at = Some(now);
        if step_exp_smooth(alpha, 1.0, OVERLAY_FADE_SPEED_IN, dt) {
            Some(Duration::ZERO)
        } else {
            None
        }
    } else {
        let anchor = *last_active_at.get_or_insert(now);
        let elapsed = now.saturating_duration_since(anchor);
        if elapsed < OVERLAY_HOLD_DELAY {
            if step_exp_smooth(alpha, 1.0, OVERLAY_FADE_SPEED_IN, dt) {
                Some(Duration::ZERO)
            } else {
                Some(OVERLAY_HOLD_DELAY - elapsed)
            }
        } else if step_exp_smooth(alpha, 0.0, OVERLAY_FADE_SPEED_OUT, dt) {
            Some(Duration::ZERO)
        } else {
            None
        }
    }
}

fn stadium_points(rect: Rect, segments_per_cap: usize) -> Vec<egui::Pos2> {
    let segs = segments_per_cap.max(2);
    let r = (rect.height() * 0.5).min(rect.width() * 0.5);
    let left_cx = rect.left() + r;
    let right_cx = rect.right() - r;
    let cy = rect.center().y;
    let has_straight_span = right_cx > left_cx + 1e-3;

    let mut pts = Vec::with_capacity((segs + 1) * 2);
    for i in 0..=segs {
        let a = -FRAC_PI_2 + PI * (i as f32 / segs as f32);
        pts.push(pos2(right_cx + r * a.cos(), cy + r * a.sin()));
    }
    let left_range = if has_straight_span {
        0..=segs
    } else {
        1..=segs - 1
    };
    for i in left_range {
        let a = FRAC_PI_2 + PI * (i as f32 / segs as f32);
        pts.push(pos2(left_cx + r * a.cos(), cy + r * a.sin()));
    }
    pts
}

fn paint_glass_pill(ui: &Ui, rect: Rect, alpha: f32) {
    let painter = ui.painter();
    if (rect.width() - rect.height()).abs() <= 1.0 {
        let center = rect.center();
        let r = rect.width().min(rect.height()) * 0.5;
        painter.circle_filled(
            center + Vec2::new(0.0, 2.5),
            r,
            with_alpha(GLASS_SHADOW, alpha),
        );
        painter.circle_filled(center, r, with_alpha(GLASS_FILL, alpha));
        painter.circle_stroke(
            center,
            (r - 0.5).max(1.0),
            Stroke::new(1.0, with_alpha(GLASS_BORDER, alpha)),
        );
        return;
    }

    const CAP_SEGMENTS: usize = 20;
    let shadow_rect = rect.translate(Vec2::new(0.0, 2.5));
    painter.add(Shape::convex_polygon(
        stadium_points(shadow_rect, CAP_SEGMENTS),
        with_alpha(GLASS_SHADOW, alpha),
        Stroke::NONE,
    ));
    painter.add(Shape::convex_polygon(
        stadium_points(rect, CAP_SEGMENTS),
        with_alpha(GLASS_FILL, alpha),
        Stroke::NONE,
    ));
    let border_rect = rect.shrink(0.5);
    if border_rect.is_positive() {
        painter.add(Shape::Path(PathShape::closed_line(
            stadium_points(border_rect, CAP_SEGMENTS),
            Stroke::new(1.0, with_alpha(GLASS_BORDER, alpha)),
        )));
    }
    let r = rect.height() * 0.5;
    let hi_left = rect.left() + r;
    let hi_right = rect.right() - r;
    if hi_right > hi_left {
        painter.line_segment(
            [
                pos2(hi_left, rect.top() + 1.0),
                pos2(hi_right, rect.top() + 1.0),
            ],
            Stroke::new(1.0, with_alpha(GLASS_HIGHLIGHT, alpha * 0.8)),
        );
    }
}

fn paint_pill_separator(ui: &Ui, x: f32, center_y: f32, height: f32, alpha: f32) {
    ui.painter().line_segment(
        [
            pos2(x, center_y - height * 0.5),
            pos2(x, center_y + height * 0.5),
        ],
        Stroke::new(1.0, with_alpha(GLASS_SEP, alpha)),
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_mini_progress_bar(
    ui: &Ui,
    root_rect: Rect,
    is_free_play: bool,
    display_pos: f64,
    trim_start: f64,
    trim_end: f64,
    duration_sec: f64,
    alpha: f32,
) {
    let w = root_rect.width().max(1.0);
    let left = root_rect.left();
    let bottom = root_rect.bottom();
    let top = bottom - 3.0;
    let frac = |sec: f64| -> f32 { (sec / duration_sec).clamp(0.0, 1.0) as f32 };
    let start_x = left + w * frac(trim_start);
    let end_x = left + w * frac(trim_end);
    let pos_x = left + w * frac(display_pos);

    let painter = ui.painter();
    painter.rect_filled(
        Rect::from_min_max(pos2(left, top), pos2(root_rect.right(), bottom)),
        CornerRadius::ZERO,
        with_alpha(SEEK_RAIL_BG, alpha),
    );
    if end_x > start_x {
        painter.rect_filled(
            Rect::from_min_max(pos2(start_x, top), pos2(end_x, bottom)),
            CornerRadius::ZERO,
            with_alpha(SEEK_TRIM_BG, alpha),
        );
    }
    let played_end = pos_x.clamp(start_x, end_x);
    if played_end > start_x {
        painter.rect_filled(
            Rect::from_min_max(pos2(start_x, top), pos2(played_end, bottom)),
            CornerRadius::ZERO,
            with_alpha(ACCENT_ORANGE, alpha),
        );
    }
    if is_free_play {
        let tick_max_x = (root_rect.right() - 2.0).max(left);
        let sx = start_x.clamp(left, tick_max_x);
        let ex = (end_x - 1.0).clamp(left, tick_max_x);
        painter.rect_filled(
            Rect::from_min_size(pos2(sx, bottom - 9.0), Vec2::new(2.0, 9.0)),
            CornerRadius::ZERO,
            with_alpha(TRIM_START_MARKER, alpha),
        );
        painter.rect_filled(
            Rect::from_min_size(pos2(ex, bottom - 9.0), Vec2::new(2.0, 9.0)),
            CornerRadius::ZERO,
            with_alpha(TRIM_END_MARKER, alpha),
        );
    }
}

fn paint_active_btn_dot(ui: &Ui, rect: Rect, btn_size: f32, color: Color32) {
    let scale = (btn_size / 36.0).clamp(0.65, 1.0);
    let r = (1.7 * scale).max(1.2);
    let y = rect.bottom() - (2.2 * scale + r);
    ui.painter()
        .circle_filled(pos2(rect.center().x, y), r, color);
}

fn paint_soft_glow(ui: &Ui, center: egui::Pos2, radius: f32, color: Color32, alpha: f32) {
    let painter = ui.painter();
    painter.circle_filled(center, radius * 1.15, with_alpha(color, alpha * 0.14));
    painter.circle_filled(center, radius * 0.72, with_alpha(color, alpha * 0.18));
}

fn paint_trash_icon(ui: &Ui, center: egui::Pos2, scale: f32, color: Color32) {
    let s = scale;
    let stroke = Stroke::new((1.4 * s).max(1.1), color);
    let p = ui.painter();
    p.line_segment(
        [
            pos2(center.x - 5.0 * s, center.y - 3.5 * s),
            pos2(center.x + 5.0 * s, center.y - 3.5 * s),
        ],
        stroke,
    );
    p.add(Shape::Path(PathShape::line(
        vec![
            pos2(center.x - 1.5 * s, center.y - 3.5 * s),
            pos2(center.x - 1.5 * s, center.y - 5.0 * s),
            pos2(center.x + 1.5 * s, center.y - 5.0 * s),
            pos2(center.x + 1.5 * s, center.y - 3.5 * s),
        ],
        stroke,
    )));
    p.add(Shape::Path(PathShape::line(
        vec![
            pos2(center.x - 3.5 * s, center.y - 3.5 * s),
            pos2(center.x - 2.9 * s, center.y + 4.5 * s),
            pos2(center.x + 2.9 * s, center.y + 4.5 * s),
            pos2(center.x + 3.5 * s, center.y - 3.5 * s),
        ],
        stroke,
    )));
    p.line_segment(
        [
            pos2(center.x - 1.0 * s, center.y - 1.0 * s),
            pos2(center.x - 1.0 * s, center.y + 2.5 * s),
        ],
        stroke,
    );
    p.line_segment(
        [
            pos2(center.x + 1.0 * s, center.y - 1.0 * s),
            pos2(center.x + 1.0 * s, center.y + 2.5 * s),
        ],
        stroke,
    );
}

fn paint_trim_start_icon(ui: &Ui, center: egui::Pos2, scale: f32, color: Color32) {
    let s = scale;
    let stroke = Stroke::new((1.7 * s).max(1.2), color);
    let p = ui.painter();
    p.line_segment(
        [
            pos2(center.x - 5.0 * s, center.y - 6.5 * s),
            pos2(center.x - 5.0 * s, center.y + 6.5 * s),
        ],
        stroke,
    );
    p.line_segment(
        [
            pos2(center.x - 5.0 * s, center.y),
            pos2(center.x + 4.0 * s, center.y),
        ],
        stroke,
    );
    p.add(Shape::Path(PathShape::line(
        vec![
            pos2(center.x + 1.0 * s, center.y - 3.0 * s),
            pos2(center.x + 4.0 * s, center.y),
            pos2(center.x + 1.0 * s, center.y + 3.0 * s),
        ],
        stroke,
    )));
}

fn paint_trim_end_icon(ui: &Ui, center: egui::Pos2, scale: f32, color: Color32) {
    let s = scale;
    let stroke = Stroke::new((1.7 * s).max(1.2), color);
    let p = ui.painter();
    p.line_segment(
        [
            pos2(center.x + 5.0 * s, center.y - 6.5 * s),
            pos2(center.x + 5.0 * s, center.y + 6.5 * s),
        ],
        stroke,
    );
    p.line_segment(
        [
            pos2(center.x + 5.0 * s, center.y),
            pos2(center.x - 4.0 * s, center.y),
        ],
        stroke,
    );
    p.add(Shape::Path(PathShape::line(
        vec![
            pos2(center.x - 1.0 * s, center.y - 3.0 * s),
            pos2(center.x - 4.0 * s, center.y),
            pos2(center.x - 1.0 * s, center.y + 3.0 * s),
        ],
        stroke,
    )));
}

fn paint_vertical_gradient(ui: &Ui, rect: Rect, top: Color32, bottom: Color32) {
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    ui.painter().add(Shape::mesh(mesh));
}

fn paint_arc(
    ui: &Ui,
    center: egui::Pos2,
    radius: f32,
    start_angle: f32,
    end_angle: f32,
    segments: usize,
    stroke: Stroke,
) {
    let n = segments.max(2);
    let points: Vec<egui::Pos2> = (0..=n)
        .map(|i| {
            let t = i as f32 / n as f32;
            let ang = start_angle + t * (end_angle - start_angle);
            pos2(center.x + radius * ang.cos(), center.y + radius * ang.sin())
        })
        .collect();
    ui.painter()
        .add(Shape::Path(PathShape::line(points, stroke)));
}

fn paint_folder_icon(ui: &Ui, center: egui::Pos2, scale: f32, color: Color32) {
    let s = 0.90 * scale;
    let points = vec![
        pos2(center.x - 6.0 * s, center.y + 4.0 * s),
        pos2(center.x - 6.0 * s, center.y - 4.0 * s),
        pos2(center.x - 2.0 * s, center.y - 4.0 * s),
        pos2(center.x, center.y - 2.0 * s),
        pos2(center.x + 6.0 * s, center.y - 2.0 * s),
        pos2(center.x + 6.0 * s, center.y + 4.0 * s),
    ];
    ui.painter().add(Shape::Path(PathShape::closed_line(
        points,
        Stroke::new((1.4 * scale).max(1.1), color),
    )));
}

fn paint_play_icon(ui: &Ui, center: egui::Pos2, scale: f32, color: Color32) {
    let s = scale;
    let offset = 1.2 * s;
    ui.painter().add(Shape::convex_polygon(
        vec![
            pos2(center.x - 4.0 * s + offset, center.y - 5.2 * s),
            pos2(center.x + 5.2 * s + offset, center.y),
            pos2(center.x - 4.0 * s + offset, center.y + 5.2 * s),
        ],
        color,
        Stroke::NONE,
    ));
}

fn paint_pause_icon(ui: &Ui, center: egui::Pos2, scale: f32, color: Color32) {
    let s = scale;
    let left_bar = Rect::from_min_max(
        pos2(center.x - 4.0 * s, center.y - 4.8 * s),
        pos2(center.x - 1.2 * s, center.y + 4.8 * s),
    );
    let right_bar = Rect::from_min_max(
        pos2(center.x + 1.2 * s, center.y - 4.8 * s),
        pos2(center.x + 4.0 * s, center.y + 4.8 * s),
    );
    ui.painter()
        .rect_filled(left_bar, CornerRadius::same(1), color);
    ui.painter()
        .rect_filled(right_bar, CornerRadius::same(1), color);
}

fn paint_stop_icon(ui: &Ui, center: egui::Pos2, scale: f32, color: Color32) {
    let sq = Rect::from_center_size(center, Vec2::splat(8.5 * scale));
    ui.painter().rect_filled(sq, CornerRadius::same(2), color);
}

fn paint_freeplay_icon(ui: &Ui, center: egui::Pos2, scale: f32, color: Color32) {
    // Matches `Main.dc.html` viewBox 20x20 infinity loop path scaled around `center`.
    let s = scale * 0.92;
    let cubic = |pts: &mut Vec<egui::Pos2>,
                 p0: (f32, f32),
                 p1: (f32, f32),
                 p2: (f32, f32),
                 p3: (f32, f32)| {
        for i in 1..=6 {
            let t = i as f32 / 6.0;
            let u = 1.0 - t;
            let x = u * u * u * p0.0
                + 3.0 * u * u * t * p1.0
                + 3.0 * u * t * t * p2.0
                + t * t * t * p3.0;
            let y = u * u * u * p0.1
                + 3.0 * u * u * t * p1.1
                + 3.0 * u * t * t * p2.1
                + t * t * t * p3.1;
            pts.push(pos2(center.x + x * s, center.y + y * s));
        }
    };
    let mut pts = Vec::with_capacity(44);
    pts.push(center);
    cubic(
        &mut pts,
        (0.0, 0.0),
        (-1.2, -1.6),
        (-2.4, -2.8),
        (-4.0, -2.8),
    );
    for i in 1..=8 {
        let ang = -PI * 0.5 - (i as f32 / 8.0) * PI;
        pts.push(pos2(
            center.x + (-4.0 + 2.8 * ang.cos()) * s,
            center.y + (2.8 * ang.sin()) * s,
        ));
    }
    cubic(&mut pts, (-4.0, 2.8), (-2.4, 2.8), (-1.2, 1.6), (0.0, 0.0));
    cubic(&mut pts, (0.0, 0.0), (1.2, 1.6), (2.4, 2.8), (4.0, 2.8));
    for i in 1..=8 {
        let ang = PI * 0.5 - (i as f32 / 8.0) * PI;
        pts.push(pos2(
            center.x + (4.0 + 2.8 * ang.cos()) * s,
            center.y + (2.8 * ang.sin()) * s,
        ));
    }
    cubic(&mut pts, (4.0, -2.8), (2.4, -2.8), (1.2, -1.6), (0.0, 0.0));
    ui.painter().add(Shape::Path(PathShape::line(
        pts,
        Stroke::new((1.55 * scale).max(1.15), color),
    )));
}

fn paint_loop_icon(ui: &Ui, center: egui::Pos2, scale: f32, color: Color32) {
    let s = scale;
    let stroke = Stroke::new((1.4 * s).max(1.1), color);
    let top_pts = vec![
        pos2(center.x - 5.0 * s, center.y - 0.8 * s),
        pos2(center.x - 5.0 * s, center.y - 2.5 * s),
        pos2(center.x - 2.8 * s, center.y - 4.2 * s),
        pos2(center.x + 4.2 * s, center.y - 4.2 * s),
    ];
    let bot_pts = vec![
        pos2(center.x + 5.0 * s, center.y + 0.8 * s),
        pos2(center.x + 5.0 * s, center.y + 2.5 * s),
        pos2(center.x + 2.8 * s, center.y + 4.2 * s),
        pos2(center.x - 4.2 * s, center.y + 4.2 * s),
    ];
    ui.painter()
        .add(Shape::Path(PathShape::line(top_pts, stroke)));
    ui.painter()
        .add(Shape::Path(PathShape::line(bot_pts, stroke)));
    ui.painter().add(Shape::Path(PathShape::line(
        vec![
            pos2(center.x + 2.1 * s, center.y - 6.2 * s),
            pos2(center.x + 4.2 * s, center.y - 4.2 * s),
            pos2(center.x + 2.1 * s, center.y - 2.2 * s),
        ],
        stroke,
    )));
    ui.painter().add(Shape::Path(PathShape::line(
        vec![
            pos2(center.x - 2.1 * s, center.y + 2.2 * s),
            pos2(center.x - 4.2 * s, center.y + 4.2 * s),
            pos2(center.x - 2.1 * s, center.y + 6.2 * s),
        ],
        stroke,
    )));
}

fn paint_mute_icon(ui: &Ui, center: egui::Pos2, scale: f32, muted: bool, alpha: f32) {
    let s = scale;
    let speaker_color = if muted {
        with_alpha(TEXT_MUTED, alpha)
    } else {
        with_alpha(TEXT_PRIMARY, alpha)
    };
    let origin = pos2(center.x - 1.6 * s, center.y);
    // Keep box + cone strictly convex (no 6-vertex concave polygon) with a tiny overlap to avoid AA seams.
    ui.painter().rect_filled(
        Rect::from_min_max(
            pos2(origin.x - 4.2 * s, origin.y - 1.8 * s),
            pos2(origin.x - 1.4 * s, origin.y + 1.8 * s),
        ),
        CornerRadius::ZERO,
        speaker_color,
    );
    ui.painter().add(Shape::convex_polygon(
        vec![
            pos2(origin.x - 1.6 * s, origin.y - 1.8 * s),
            pos2(origin.x + 1.6 * s, origin.y - 4.4 * s),
            pos2(origin.x + 1.6 * s, origin.y + 4.4 * s),
            pos2(origin.x - 1.6 * s, origin.y + 1.8 * s),
        ],
        speaker_color,
        Stroke::NONE,
    ));

    if muted {
        let x_col = with_alpha(MUTE_ACTIVE, alpha);
        let x_c = pos2(origin.x + 5.2 * s, origin.y);
        let sw = (1.5 * s).max(1.1);
        ui.painter().line_segment(
            [
                pos2(x_c.x - 2.2 * s, x_c.y - 2.2 * s),
                pos2(x_c.x + 2.2 * s, x_c.y + 2.2 * s),
            ],
            Stroke::new(sw, x_col),
        );
        ui.painter().line_segment(
            [
                pos2(x_c.x - 2.2 * s, x_c.y + 2.2 * s),
                pos2(x_c.x + 2.2 * s, x_c.y - 2.2 * s),
            ],
            Stroke::new(sw, x_col),
        );
    } else {
        let wave_stroke = Stroke::new((1.3 * s).max(1.0), speaker_color);
        let arc_origin = pos2(origin.x + 1.2 * s, origin.y);
        paint_arc(
            ui,
            arc_origin,
            3.3 * s,
            -TAU / 8.0,
            TAU / 8.0,
            8,
            wave_stroke,
        );
        paint_arc(
            ui,
            arc_origin,
            5.8 * s,
            -TAU / 7.0,
            TAU / 7.0,
            10,
            wave_stroke,
        );
    }
}

fn hover_brighten(color: Color32, hovered: bool) -> Color32 {
    if !hovered {
        return color;
    }
    let lift = |c: u8| -> u8 { c.saturating_add(((255 - c) / 5).max(12)) };
    Color32::from_rgba_unmultiplied(lift(color.r()), lift(color.g()), lift(color.b()), color.a())
}

fn with_alpha(color: Color32, alpha: f32) -> Color32 {
    color.gamma_multiply(alpha.clamp(0.0, 1.0))
}

fn fit_aspect_rect(bounds: Rect, aspect: f32) -> Rect {
    let bw = bounds.width().max(1.0);
    let bh = bounds.height().max(1.0);
    let safe_aspect = if aspect.is_finite() && aspect > 0.01 {
        aspect
    } else {
        16.0 / 9.0
    };

    let (w, h) = if bw / bh > safe_aspect {
        (bh * safe_aspect, bh)
    } else {
        (bw, bw / safe_aspect)
    };

    Rect::from_center_size(bounds.center(), Vec2::new(w, h))
}

fn file_name_str(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| path.display().to_string())
}

fn format_metadata_specs(meta: &MediaMetadata) -> String {
    let mut out = if meta.fps > 0.0 {
        format!(
            "{}×{}  ·  {:.2} fps  ·  {}",
            meta.width, meta.height, meta.fps, meta.video_codec
        )
    } else {
        format!("{}×{}  ·  {}", meta.width, meta.height, meta.video_codec)
    };
    if !meta.has_audio {
        out.push_str("  ·  No Audio");
    }
    out
}

fn format_time_ms(sec: f64) -> String {
    let clamped = if sec.is_finite() && sec >= 0.0 {
        sec
    } else {
        0.0
    };
    // Truncate fractional milliseconds toward zero (with a 1 ns guard against IEEE-754
    // representation like `122.99999999999999`) so displayed timestamps match FL Studio
    // and Fruity Video Player (e.g., 64 beats @ 140 BPM = `27.4285714s` -> `00:27.428`).
    let total_ms = (clamped * 1000.0 + 1e-6).floor() as u64;
    let mins = total_ms / 60_000;
    let secs = (total_ms / 1_000) % 60;
    let ms = total_ms % 1_000;
    format!("{mins:02}:{secs:02}.{ms:03}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_metrics_fit_vertical_and_responsive_tiers() {
        for &(w, h, exp_side_btns, exp_side_times, exp_scale) in &[
            (1024.0_f32, 620.0_f32, true, true, 0.98_f32),
            (580.0, 400.0, true, true, 0.98),
            (520.0, 320.0, true, true, 0.98),
            (480.0, 300.0, true, false, 0.98),
            (330.0, 240.0, true, false, 0.98),
            (300.0, 200.0, false, false, 0.98),
            (240.0, 150.0, false, false, 0.82),
            (600.0, 150.0, true, true, 0.98),
        ] {
            let m = ControlMetrics::for_size(w, h);
            assert_eq!(m.show_side_buttons, exp_side_btns, "{w}x{h} side buttons");
            assert_eq!(m.show_side_times, exp_side_times, "{w}x{h} side times");
            assert!(
                (m.icon_scale() - exp_scale).abs() < 1e-5,
                "{w}x{h} icon_scale={} != {exp_scale}",
                m.icon_scale()
            );
            assert!(
                m.bottom_content_height() + m.header_h <= h,
                "{w}x{h} overflows vertically: bottom={} + header={}",
                m.bottom_content_height(),
                m.header_h
            );
        }
    }

    #[test]
    fn overlay_holds_for_delay_before_fading_and_restores_on_hover() {
        let t0 = Instant::now();
        let mut alpha = 1.0_f32;
        let mut anchor = Some(t0);

        let wait = step_zone_overlay(
            &mut alpha,
            &mut anchor,
            false,
            t0 + Duration::from_millis(600),
            0.033,
        );
        assert_eq!(alpha, 1.0);
        assert!(wait.is_some_and(|d| d >= Duration::from_millis(550)));

        let wait_fade = step_zone_overlay(
            &mut alpha,
            &mut anchor,
            false,
            t0 + OVERLAY_HOLD_DELAY + Duration::from_millis(125),
            0.125,
        );
        assert!(alpha < 1.0 && alpha > 0.0);
        assert_eq!(wait_fade, Some(Duration::ZERO));

        step_zone_overlay(
            &mut alpha,
            &mut anchor,
            false,
            t0 + OVERLAY_HOLD_DELAY + Duration::from_millis(750),
            0.65,
        );
        assert_eq!(alpha, 0.0);

        let restore_t = t0 + Duration::from_secs(2);
        let wait_in = step_zone_overlay(&mut alpha, &mut anchor, true, restore_t, 0.125);
        assert!(alpha > 0.4 && alpha < 1.0);
        assert_eq!(wait_in, Some(Duration::ZERO));
        assert_eq!(anchor, Some(restore_t));
    }

    #[test]
    fn volume_arc_color_smoothly_transitions_pro_audio_stops() {
        let color_for_db = |db: f32| volume_arc_color((db + 60.0) / 72.0);

        assert_eq!(color_for_db(-60.0), KNOB_WHITE);
        assert_eq!(color_for_db(-36.0), KNOB_WHITE);
        let mid_wg = color_for_db(-24.0);
        assert!(mid_wg.r() > KNOB_GREEN.r() && mid_wg.r() < KNOB_WHITE.r());
        assert_eq!(color_for_db(-12.0), KNOB_GREEN);
        assert_eq!(color_for_db(0.0), KNOB_GREEN);
        let mid_gy = color_for_db(3.0);
        assert!(mid_gy.r() > KNOB_GREEN.r() && mid_gy.r() < KNOB_YELLOW.r());
        assert_eq!(color_for_db(6.0), KNOB_YELLOW);
        let mid_yr = color_for_db(9.0);
        assert!(mid_yr.g() < KNOB_YELLOW.g() && mid_yr.g() > KNOB_RED.g());
        assert_eq!(color_for_db(12.0), KNOB_RED);
    }

    #[test]
    fn host_size_sync_handles_dpi_mismatch_and_host_denial() {
        let target = Vec2::new(800.0, 500.0);

        // 100% DPI or already synchronized host: immediate Idle with zero commands.
        let s0 = step_host_size_sync(
            HostSizeSync::CheckParent,
            Some(((800, 500), (800, 500))),
            target,
            1.0,
        );
        assert_eq!(s0.next_state, HostSizeSync::Idle);
        assert_eq!(s0.inner_size_cmd, None);

        // 125% DPI where host opened at 800x500 while baseview created 1000x625 child:
        // shrinks child to parent (640x400 logical) first, then requests exact target (800x500),
        // then settles cleanly when host honors resizeView to 1000x625.
        let s1 = step_host_size_sync(
            HostSizeSync::CheckParent,
            Some(((800, 500), (1000, 625))),
            target,
            1.25,
        );
        assert_eq!(s1.next_state, HostSizeSync::RequestTarget(target));
        assert_eq!(s1.inner_size_cmd, Some(Vec2::new(640.0, 400.0)));

        let s2 = step_host_size_sync(s1.next_state, Some(((800, 500), (800, 500))), target, 1.25);
        assert_eq!(s2.inner_size_cmd, Some(target));
        let s3 = step_host_size_sync(
            s2.next_state,
            Some(((1000, 625), (1000, 625))),
            target,
            1.25,
        );
        assert_eq!(s3.next_state, HostSizeSync::Idle);
        assert_eq!(s3.inner_size_cmd, None);

        // Host denies resize (parent stays 800x500): retries once, then clamps child to 640x400.
        let d1 = step_host_size_sync(s2.next_state, Some(((800, 500), (1000, 625))), target, 1.25);
        assert!(d1.retry_after_16ms);
        let d2 = step_host_size_sync(d1.next_state, Some(((800, 500), (1000, 625))), target, 1.25);
        assert_eq!(d2.next_state, HostSizeSync::Idle);
        assert_eq!(d2.inner_size_cmd, Some(Vec2::new(640.0, 400.0)));
    }

    #[test]
    fn format_time_ms_truncates_to_match_fl_studio_and_preserves_exact_ms() {
        // 64 beats @ 140 BPM = 27.4285714...s -> Fruity Video Player displays 00:27.428.
        let fl_beat_64 = 64.0 * (60.0 / 140.0);
        assert_eq!(format_time_ms(fl_beat_64), "00:27.428");
        assert_eq!(format_time_ms(0.123), "00:00.123");
        assert_eq!(format_time_ms(0.029), "00:00.029");
        assert_eq!(format_time_ms(0.0), "00:00.000");
        assert_eq!(format_time_ms(-1.0), "00:00.000");
    }

    #[test]
    fn stadium_points_has_no_degenerate_micro_segments() {
        let pill_rect = Rect::from_min_size(pos2(10.0, 20.0), Vec2::new(70.0, 33.0));
        for rect in [pill_rect, pill_rect.shrink(0.5)] {
            let pts = stadium_points(rect, 20);
            assert_eq!(pts.len(), 42);
            for i in 0..pts.len() {
                let a = pts[i];
                let b = pts[(i + 1) % pts.len()];
                assert!(
                    a.distance(b) >= 1.0,
                    "degenerate segment {i} ({a:?} -> {b:?}) in {rect:?}"
                );
                assert!(
                    a.x >= rect.left() - 1e-4
                        && a.x <= rect.right() + 1e-4
                        && a.y >= rect.top() - 1e-4
                        && a.y <= rect.bottom() + 1e-4,
                    "point {a:?} outside {rect:?}"
                );
            }
        }
    }
}
