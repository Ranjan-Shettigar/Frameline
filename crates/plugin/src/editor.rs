//! `nice-plug-egui` (`wgpu`) video player viewport, auto-hide overlay controls, timeline seek bar,
//! and rotary volume knob matching the reference UI design.

use crate::SharedPluginState;
use crate::drop_target::{DropTargetGuard, query_parent_and_child_client_sizes};
use crate::params::{MIN_EDITOR_HEIGHT, MIN_EDITOR_WIDTH, PlaybackModeParam};
use egui::{
    Align2, Color32, ColorImage, CornerRadius, CursorIcon, FontId, Image, Key as EguiKey, Label,
    Mesh, Rect, RichText, Sense, Shape, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui,
    UiBuilder, Vec2, epaint::PathShape, load::SizedTexture, pos2,
};
use nice_plug::context::gui::GuiContext;
use nice_plug::prelude::*;
use nice_plug_egui::baseview::{HandlerError, WindowSize};
use nice_plug_egui::resizable_window::ResizableWindow;
use nice_plug_egui::{Frame, Key as BaseviewKey, KeyCapture, NiceEguiApp};
use raw_window_handle::HasWindowHandle;
use std::f32::consts::{PI, TAU};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use video_player_media::{FrameReceiver, MediaCommand, MediaMetadata, MediaStatus};
use video_player_sync::{FreePlayCommand, Seconds};

const VIEWPORT_HINT_HYSTERESIS_PX: i32 = 8;
const VIEWPORT_RESIZE_DEBOUNCE: Duration = Duration::from_millis(180);
const SCRUB_SEEK_MIN_STEP_SEC: f64 = 0.025;
const PLAYHEAD_REFRESH_INTERVAL: Duration = Duration::from_millis(33);
const OVERLAY_FADE_DURATION_SEC: f32 = 0.20;

const BG_CANVAS: Color32 = Color32::from_rgb(0x20, 0x26, 0x2b);
const BG_VIDEO: Color32 = Color32::from_rgb(0x0b, 0x0d, 0x0f);
const OVERLAY_BASE_RGB: (u8, u8, u8) = (0x0b, 0x0d, 0x0f);
const OVERLAY_MAX_ALPHA: u8 = 235; // rgba(11, 13, 15, 0.92)
const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xe8, 0xed, 0xf0);
const TEXT_SECONDARY: Color32 = Color32::from_rgb(0xc4, 0xcc, 0xd2);
const TEXT_MUTED: Color32 = Color32::from_rgb(0x9a, 0xa7, 0xb2);
const BTN_NEUTRAL: Color32 = Color32::from_rgb(0x35, 0x40, 0x4a);
const BTN_DISABLED_BG: Color32 = Color32::from_rgb(0x2a, 0x33, 0x3b);
const BTN_DISABLED_FG: Color32 = Color32::from_rgb(0x6f, 0x7c, 0x87);
const ACCENT_ORANGE: Color32 = Color32::from_rgb(0xff, 0x9b, 0x3d);
const TOGGLE_ON_BG: Color32 = Color32::from_rgb(0x5a, 0x41, 0x25);
const TOGGLE_ON_FG: Color32 = Color32::from_rgb(0xff, 0xb0, 0x66);
const MUTE_ACTIVE: Color32 = Color32::from_rgb(0xe0, 0x5a, 0x5a);
const TRACK_BG: Color32 = Color32::from_rgba_premultiplied(64, 64, 64, 64);
const TOOLTIP_BG: Color32 = Color32::from_rgb(0x0b, 0x0d, 0x0f);
const ERROR_BANNER_BG: Color32 = Color32::from_rgb(0x5a, 0x18, 0x18);

#[derive(Debug, Clone, Copy)]
enum HostSizeSync {
    Idle,
    CheckParent,
    RestoreExact(Vec2),
}

#[derive(Debug, Clone, Copy)]
struct ControlMetrics {
    pad_x: f32,
    pad_bottom: f32,
    btn: f32,
    open_w: f32,
    open_show_text: bool,
    gap_tight: f32,
    gap_group: f32,
    seek_gap_y: f32,
    seek_row_h: f32,
    show_timestamps: bool,
    ts_w: f32,
    ts_gap: f32,
    knob_arc_r: f32,
    knob_dial_r: f32,
    knob_stroke: f32,
    header_h: f32,
    show_specs: bool,
}

impl ControlMetrics {
    fn for_width(width: f32) -> Self {
        if width >= 340.0 {
            Self {
                pad_x: 10.0,
                pad_bottom: 12.0,
                btn: 32.0,
                open_w: 78.0,
                open_show_text: true,
                gap_tight: 6.0,
                gap_group: 10.0,
                seek_gap_y: 8.0,
                seek_row_h: 18.0,
                show_timestamps: true,
                ts_w: 68.0,
                ts_gap: 10.0,
                knob_arc_r: 12.0,
                knob_dial_r: 8.0,
                knob_stroke: 2.5,
                header_h: 38.0,
                show_specs: true,
            }
        } else if width >= 260.0 {
            Self {
                pad_x: 8.0,
                pad_bottom: 12.0,
                btn: 28.0,
                open_w: 28.0,
                open_show_text: false,
                gap_tight: 4.0,
                gap_group: 6.0,
                seek_gap_y: 6.0,
                seek_row_h: 16.0,
                show_timestamps: true,
                ts_w: 62.0,
                ts_gap: 8.0,
                knob_arc_r: 10.5,
                knob_dial_r: 7.0,
                knob_stroke: 2.2,
                header_h: 34.0,
                show_specs: false,
            }
        } else {
            Self {
                pad_x: 6.0,
                pad_bottom: 12.0,
                btn: 24.0,
                open_w: 24.0,
                open_show_text: false,
                gap_tight: 4.0,
                gap_group: 6.0,
                seek_gap_y: 5.0,
                seek_row_h: 16.0,
                show_timestamps: false,
                ts_w: 0.0,
                ts_gap: 0.0,
                knob_arc_r: 9.0,
                knob_dial_r: 6.0,
                knob_stroke: 2.0,
                header_h: 32.0,
                show_specs: false,
            }
        }
    }

    #[inline]
    fn icon_scale(&self) -> f32 {
        self.btn / 32.0
    }

    #[inline]
    fn square_radius(&self) -> CornerRadius {
        CornerRadius::same((6.0 * self.icon_scale()).round().clamp(4.0, 8.0) as u8)
    }

    #[inline]
    fn circle_radius(&self) -> CornerRadius {
        CornerRadius::same((self.btn * 0.5).ceil() as u8)
    }
}

/// Embedded `egui` editor application for `Video Player`.
pub struct VideoPlayerApp {
    shared: Arc<SharedPluginState>,
    gui_context: Option<GuiContext>,
    egui_ctx: Option<egui::Context>,
    frame_rx: Option<FrameReceiver>,
    texture: Option<TextureHandle>,
    last_uploaded_gen: u64,
    drop_target: Option<DropTargetGuard>,
    file_dialog_open: Arc<AtomicBool>,
    last_viewport_hint: (u32, u32),
    pending_viewport_hint: Option<((u32, u32), Instant)>,
    dismissed_error: Option<String>,
    free_play_scrub_sec: f64,
    last_sent_scrub_sec: f64,
    scrubbing: bool,
    knob_dragging: bool,
    overlay_alpha: f32,
    last_overlay_tick: Option<Instant>,
    applied_size_restore_gen: u64,
    initial_logical_size: Vec2,
    host_size_sync: HostSizeSync,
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
            texture: None,
            last_uploaded_gen: 0,
            drop_target: None,
            file_dialog_open: Arc::new(AtomicBool::new(false)),
            last_viewport_hint: (0, 0),
            pending_viewport_hint: None,
            dismissed_error: None,
            free_play_scrub_sec: 0.0,
            last_sent_scrub_sec: 0.0,
            scrubbing: false,
            knob_dragging: false,
            overlay_alpha: 1.0,
            last_overlay_tick: None,
            applied_size_restore_gen: initial_size_restore_gen,
            initial_logical_size: Vec2::new(w, h),
            host_size_sync: HostSizeSync::Idle,
        }
    }

    fn sync_host_window_size(&mut self, ui: &mut Ui, frame: &Frame) {
        match self.host_size_sync {
            HostSizeSync::Idle => {}
            HostSizeSync::CheckParent => {
                let sizes = frame
                    .baseview_window()
                    .window_handle()
                    .ok()
                    .and_then(|h| query_parent_and_child_client_sizes(h.as_raw()));
                let Some(((parent_w, parent_h), (child_w, child_h))) = sizes else {
                    self.host_size_sync = HostSizeSync::Idle;
                    return;
                };

                let target = self.initial_logical_size;
                let ppp = ui.pixels_per_point();
                let exp_w = (target.x * ppp).round() as i32;
                let exp_h = (target.y * ppp).round() as i32;
                let mismatch = (parent_w - exp_w).abs() > 2
                    || (parent_h - exp_h).abs() > 2
                    || (parent_w - child_w).abs() > 2
                    || (parent_h - child_h).abs() > 2;
                if !mismatch {
                    self.host_size_sync = HostSizeSync::Idle;
                    return;
                }

                // `baseview` ignores same-size `resize()` calls, so nudge by 1 px across two
                // paints to force `IPlugFrame::resizeView` after `nice-plug` marks the editor open.
                if (child_w - exp_w).abs() <= 1 && (child_h - exp_h).abs() <= 1 {
                    let nudge_w = if target.x + 1.0 <= 3840.0 {
                        target.x + 1.0
                    } else {
                        target.x - 1.0
                    };
                    self.host_size_sync = HostSizeSync::RestoreExact(target);
                    ui.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(
                        nudge_w, target.y,
                    )));
                    ui.ctx().request_repaint();
                    self.shared.repaint_notifier.request_repaint();
                } else {
                    self.host_size_sync = HostSizeSync::Idle;
                    ui.send_viewport_cmd(egui::ViewportCommand::InnerSize(target));
                }
            }
            HostSizeSync::RestoreExact(target) => {
                self.host_size_sync = HostSizeSync::Idle;
                ui.send_viewport_cmd(egui::ViewportCommand::InnerSize(target));
            }
        }
    }

    fn handle_keyboard(&mut self, ui: &Ui, frame: &mut Frame, status: &MediaStatus) {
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
            status,
            MediaStatus::Ready { metadata } if metadata.duration.is_some_and(|d| d.as_f64() > 0.0)
        );
        if toggle_space && has_duration {
            let next_playing = !self.shared.free_play_playing();
            self.shared
                .send_free_play_command(FreePlayCommand::SetPlaying(next_playing));
        }
    }

    fn update_overlay_alpha(&mut self, ui: &Ui, status: &MediaStatus) {
        let is_playing = self.shared.playback_target.is_playing();
        let pointer_inside = ui.input(|i| i.pointer.hover_pos().is_some());
        let always_visible = !matches!(status, MediaStatus::Ready { .. })
            || !is_playing
            || self.scrubbing
            || self.knob_dragging
            || self.file_dialog_open.load(Ordering::Acquire);

        let target = if always_visible || pointer_inside {
            1.0_f32
        } else {
            0.0_f32
        };

        let now = Instant::now();
        let dt = self
            .last_overlay_tick
            .replace(now)
            .map_or(0.0_f32, |prev| (now - prev).as_secs_f32().clamp(0.0, 0.1));

        let diff = target - self.overlay_alpha;
        if diff.abs() <= 0.005 {
            self.overlay_alpha = target;
        } else {
            let step = dt / OVERLAY_FADE_DURATION_SEC;
            if diff > 0.0 {
                self.overlay_alpha = (self.overlay_alpha + step).min(target);
            } else {
                self.overlay_alpha = (self.overlay_alpha - step).max(target);
            }
            ui.ctx().request_repaint();
        }
    }

    fn pull_and_upload_frame(&mut self, ctx: &egui::Context, status: &MediaStatus) {
        if matches!(status, MediaStatus::Empty | MediaStatus::Error { .. }) {
            self.texture = None;
        }
        if self.frame_rx.is_none() {
            self.frame_rx = self.shared.take_pending_frame_rx();
        }
        let Some(frame_rx) = &mut self.frame_rx else {
            return;
        };

        let fresh = frame_rx.poll_latest().is_some();
        let current = frame_rx.current();
        if current.width == 0 || current.height == 0 {
            if fresh {
                self.texture = None;
                self.last_uploaded_gen = current.generation;
            }
            return;
        }

        let needs_upload =
            fresh || self.texture.is_none() || current.generation != self.last_uploaded_gen;
        if !needs_upload {
            return;
        }

        let expected_len = (current.width as usize)
            .saturating_mul(current.height as usize)
            .saturating_mul(4);
        if current.rgba.len() != expected_len {
            return;
        }

        let image = ColorImage::from_rgba_unmultiplied(
            [current.width as usize, current.height as usize],
            &current.rgba,
        );
        if let Some(tex) = &mut self.texture {
            tex.set(image, TextureOptions::LINEAR);
        } else {
            self.texture = Some(ctx.load_texture("video_frame", image, TextureOptions::LINEAR));
        }
        self.last_uploaded_gen = current.generation;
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
            .name("video-player-file-picker".to_string())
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

    fn render_video_canvas(
        &mut self,
        ui: &mut Ui,
        root_rect: Rect,
        status: &MediaStatus,
        metrics: &ControlMetrics,
    ) {
        let canvas_bg = if self.texture.is_some() {
            BG_VIDEO
        } else {
            BG_CANVAS
        };
        ui.painter().rect_filled(root_rect, 0.0, canvas_bg);
        self.update_viewport_hint(ui, root_rect);

        if let Some(tex) = &self.texture {
            let aspect = match status {
                MediaStatus::Ready { metadata } if metadata.height > 0 => {
                    metadata.width as f32 / metadata.height as f32
                }
                _ => {
                    let s = tex.size_vec2();
                    if s.y > 0.0 { s.x / s.y } else { 16.0 / 9.0 }
                }
            };
            let fitted = fit_aspect_rect(root_rect, aspect);
            Image::new(SizedTexture::new(tex.id(), fitted.size())).paint_at(ui, fitted);
        } else {
            let bottom_reserved =
                metrics.pad_bottom + metrics.btn + metrics.seek_gap_y + metrics.seek_row_h + 6.0;
            let top_clear = (root_rect.top() + metrics.header_h + 4.0).min(root_rect.bottom());
            let bottom_clear = (root_rect.bottom() - bottom_reserved).max(top_clear);
            let inset_x = (metrics.pad_x * 1.4).min(root_rect.width() * 0.15);
            let drop_rect = Rect::from_min_max(
                pos2(root_rect.left() + inset_x, top_clear),
                pos2(
                    (root_rect.right() - inset_x).max(root_rect.left() + inset_x),
                    bottom_clear,
                ),
            );
            if drop_rect.width() > 48.0 && drop_rect.height() > 28.0 {
                ui.painter().rect_stroke(
                    drop_rect,
                    CornerRadius::same(8),
                    Stroke::new(1.5, BTN_NEUTRAL),
                    StrokeKind::Inside,
                );
            }
            let prompt = match status {
                MediaStatus::Loading { path } => {
                    format!("Loading {}...", file_name_str(path))
                }
                _ if root_rect.width() < 280.0 => "Drop video or click Open".to_string(),
                _ => "Drop a video file here or click Open...".to_string(),
            };
            let center = if drop_rect.height() > 20.0 {
                drop_rect.center()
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

    fn render_top_overlay(
        &mut self,
        ui: &mut Ui,
        root_rect: Rect,
        status: &MediaStatus,
        metrics: &ControlMetrics,
    ) {
        let alpha = self.overlay_alpha;
        if alpha <= 0.01 {
            return;
        }

        let y_off = -8.0 * (1.0 - alpha);
        let grad_h = (metrics.header_h + 36.0).min(root_rect.height() * 0.38);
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

        // 1) Optional Clear button on far right.
        if matches!(
            status,
            MediaStatus::Ready { .. } | MediaStatus::Error { .. }
        ) {
            let clear_w = 50.0_f32;
            let clear_h = 24.0_f32;
            let clear_rect = Rect::from_min_size(
                pos2(right_cursor - clear_w, header_center_y - clear_h * 0.5),
                Vec2::new(clear_w, clear_h),
            );
            let resp = ui
                .interact(
                    clear_rect,
                    ui.make_persistent_id("vp_clear_btn"),
                    Sense::click(),
                )
                .on_hover_text("Clear video");
            if resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            let bg = with_alpha(hover_brighten(BTN_NEUTRAL, resp.hovered()), alpha);
            let fg = with_alpha(TEXT_PRIMARY, alpha);
            ui.painter()
                .rect_filled(clear_rect, CornerRadius::same(5), bg);
            ui.painter().text(
                clear_rect.center(),
                Align2::CENTER_CENTER,
                "Clear",
                FontId::proportional(12.0),
                fg,
            );
            if resp.clicked() {
                self.shared.unload_video();
            }
            right_cursor = clear_rect.left() - 10.0;
        }

        // 2) Optional non-wrapping video specs to the left of Clear.
        if metrics.show_specs
            && let MediaStatus::Ready { metadata } = status
        {
            let specs = format_metadata_specs(metadata);
            let specs_color = with_alpha(TEXT_SECONDARY, alpha);
            let galley =
                ui.painter()
                    .layout_no_wrap(specs, FontId::proportional(11.5), specs_color);
            let specs_w = galley.size().x;
            if right_cursor - specs_w > content_left + 110.0 {
                let specs_pos = pos2(
                    right_cursor - specs_w,
                    header_center_y - galley.size().y * 0.5,
                );
                ui.painter().galley(specs_pos, galley, specs_color);
                right_cursor -= specs_w + 10.0;
            }
        }

        // 3) Truncated title in remaining left space.
        let title_max_x = right_cursor.max(content_left + 32.0);
        let title_rect = Rect::from_min_max(
            pos2(content_left, header_center_y - 11.0),
            pos2(title_max_x, header_center_y + 11.0),
        );
        let (title_text, title_color) = match status {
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
        let title_size = if root_rect.width() < 280.0 {
            12.5
        } else {
            13.5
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
        if let MediaStatus::Error { message, .. } = status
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
            ui.painter().rect_filled(
                dismiss_rect,
                CornerRadius::same(4),
                hover_brighten(BTN_NEUTRAL, dismiss_resp.hovered()),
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
        } else if !matches!(status, MediaStatus::Error { .. }) {
            self.dismissed_error = None;
        }
    }

    fn render_bottom_overlay(
        &mut self,
        ui: &mut Ui,
        root_rect: Rect,
        status: &MediaStatus,
        metrics: &ControlMetrics,
        setter: &ParamSetter<'_>,
    ) {
        let alpha = self.overlay_alpha;
        if alpha <= 0.01 {
            return;
        }

        let duration_sec = match status {
            MediaStatus::Ready { metadata } => metadata.duration.map_or(0.0, Seconds::as_f64),
            _ => 0.0,
        };
        let is_free_play = self.shared.params.mode.value() == PlaybackModeParam::FreePlay;

        let y_off = 8.0 * (1.0 - alpha);
        let content_h = metrics.pad_bottom + metrics.btn + metrics.seek_gap_y + metrics.seek_row_h;
        let grad_h = (content_h + 28.0).min(root_rect.height() * 0.58);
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
        let inner_right = (root_rect.right() - metrics.pad_x).max(inner_left + 120.0);

        let controls_y = root_rect.bottom() - metrics.pad_bottom - metrics.btn + y_off;
        let seek_y = controls_y - metrics.seek_gap_y - metrics.seek_row_h;

        // --- Row 1: Elapsed timestamp | Seek bar | Total duration ---
        let display_pos = if is_free_play {
            if self.scrubbing {
                self.free_play_scrub_sec.clamp(0.0, duration_sec.max(0.0))
            } else {
                let live = self.shared.free_play_position_sec();
                self.free_play_scrub_sec = live.clamp(0.0, duration_sec.max(0.0));
                self.free_play_scrub_sec
            }
        } else {
            self.scrubbing = false;
            let pos = self.shared.playback_target.playhead_seconds();
            if duration_sec > 0.0 {
                pos.clamp(0.0, duration_sec)
            } else {
                pos
            }
        };

        let elapsed_str = format_time_ms(display_pos);
        let duration_text = if duration_sec > 0.0 {
            format_time_ms(duration_sec)
        } else {
            "--:--.---".to_string()
        };

        if metrics.show_timestamps {
            let ts_font_size = if metrics.btn >= 32.0 { 12.0 } else { 11.0 };
            let ts_font = FontId::monospace(ts_font_size);
            let elapsed_color = if duration_sec > 0.0 {
                ACCENT_ORANGE
            } else {
                TEXT_MUTED
            };
            let seek_center_y = seek_y + metrics.seek_row_h * 0.5;
            ui.painter().text(
                pos2(inner_left + metrics.ts_w, seek_center_y),
                Align2::RIGHT_CENTER,
                &elapsed_str,
                ts_font.clone(),
                with_alpha(elapsed_color, alpha),
            );
            ui.painter().text(
                pos2(inner_right - metrics.ts_w, seek_center_y),
                Align2::LEFT_CENTER,
                &duration_text,
                ts_font,
                with_alpha(TEXT_SECONDARY, alpha),
            );
        }

        let track_left = if metrics.show_timestamps {
            inner_left + metrics.ts_w + metrics.ts_gap
        } else {
            inner_left
        };
        let track_right = if metrics.show_timestamps {
            (inner_right - metrics.ts_w - metrics.ts_gap).max(track_left + 24.0)
        } else {
            inner_right.max(track_left + 24.0)
        };
        let track_outer = Rect::from_min_max(
            pos2(track_left, seek_y),
            pos2(track_right, seek_y + metrics.seek_row_h),
        );
        self.render_seek_bar(
            ui,
            track_outer,
            is_free_play,
            display_pos,
            duration_sec,
            alpha,
            metrics,
            (!metrics.show_timestamps).then(|| format!("{elapsed_str} / {duration_text}")),
        );

        // --- Row 2: Transport/Mode controls (left) & Mute/Volume knob (right) ---
        let mut x = inner_left;
        let btn = metrics.btn;
        let icon_scale = metrics.icon_scale();
        let sq_radius = metrics.square_radius();
        let circle_radius = metrics.circle_radius();

        // 1. Open... button (text + icon in Standard; icon-only in Compact/Mini)
        let open_rect = Rect::from_min_size(pos2(x, controls_y), Vec2::new(metrics.open_w, btn));
        let picker_busy = self.file_dialog_open.load(Ordering::Acquire);
        let open_resp = ui
            .interact(
                open_rect,
                ui.make_persistent_id("vp_open_btn"),
                if picker_busy {
                    Sense::hover()
                } else {
                    Sense::click()
                },
            )
            .on_hover_text("Open video file (or drag & drop onto viewport)");
        if !picker_busy && open_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let open_bg = if picker_busy {
            BTN_DISABLED_BG
        } else {
            hover_brighten(BTN_NEUTRAL, open_resp.hovered())
        };
        let open_fg = if picker_busy {
            BTN_DISABLED_FG
        } else {
            TEXT_PRIMARY
        };
        ui.painter()
            .rect_filled(open_rect, sq_radius, with_alpha(open_bg, alpha));
        if metrics.open_show_text {
            paint_folder_icon(
                ui,
                pos2(open_rect.left() + 15.0, open_rect.center().y),
                icon_scale,
                with_alpha(open_fg, alpha),
            );
            ui.painter().text(
                pos2(open_rect.left() + 26.0, open_rect.center().y),
                Align2::LEFT_CENTER,
                "Open...",
                FontId::proportional(12.5),
                with_alpha(open_fg, alpha),
            );
        } else {
            paint_folder_icon(
                ui,
                open_rect.center(),
                icon_scale,
                with_alpha(open_fg, alpha),
            );
        }
        if open_resp.clicked() && !picker_busy {
            self.spawn_file_picker();
        }
        x += metrics.open_w + metrics.gap_group;

        // 2. Play / Pause circular button
        let can_transport = is_free_play && duration_sec > 0.0;
        let is_playing = is_free_play && self.shared.free_play_playing();
        let play_rect = Rect::from_min_size(pos2(x, controls_y), Vec2::splat(btn));
        let play_tip = if !is_free_play {
            "Controlled by DAW transport — click Free-Play toggle for manual playback"
        } else if duration_sec <= 0.0 {
            "Load a video file to play"
        } else if is_playing {
            "Pause (Space)"
        } else {
            "Play (Space)"
        };
        let play_resp = ui
            .interact(
                play_rect,
                ui.make_persistent_id("vp_play_btn"),
                if can_transport {
                    Sense::click()
                } else {
                    Sense::hover()
                },
            )
            .on_hover_text(play_tip);
        if can_transport && play_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let (play_bg, play_fg) = if can_transport {
            (
                hover_brighten(ACCENT_ORANGE, play_resp.hovered()),
                BG_CANVAS,
            )
        } else {
            (BTN_DISABLED_BG, BTN_DISABLED_FG)
        };
        ui.painter()
            .rect_filled(play_rect, circle_radius, with_alpha(play_bg, alpha));
        if is_playing && can_transport {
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
        if can_transport && play_resp.clicked() {
            self.shared
                .send_free_play_command(FreePlayCommand::SetPlaying(!is_playing));
        }
        x += btn + metrics.gap_tight;

        // 3. Stop circular button
        let stop_rect = Rect::from_min_size(pos2(x, controls_y), Vec2::splat(btn));
        let stop_tip = if can_transport {
            "Stop and rewind to 00:00.000"
        } else if !is_free_play {
            "Controlled by DAW transport — click Free-Play toggle for manual playback"
        } else {
            "Stop"
        };
        let stop_resp = ui
            .interact(
                stop_rect,
                ui.make_persistent_id("vp_stop_btn"),
                if can_transport {
                    Sense::click()
                } else {
                    Sense::hover()
                },
            )
            .on_hover_text(stop_tip);
        if can_transport && stop_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let (stop_bg, stop_fg) = if can_transport {
            (
                hover_brighten(BTN_NEUTRAL, stop_resp.hovered()),
                TEXT_PRIMARY,
            )
        } else {
            (BTN_DISABLED_BG, BTN_DISABLED_FG)
        };
        ui.painter()
            .rect_filled(stop_rect, circle_radius, with_alpha(stop_bg, alpha));
        paint_stop_icon(
            ui,
            stop_rect.center(),
            icon_scale,
            with_alpha(stop_fg, alpha),
        );
        if can_transport && stop_resp.clicked() {
            self.free_play_scrub_sec = 0.0;
            self.last_sent_scrub_sec = 0.0;
            self.scrubbing = false;
            self.shared.send_free_play_command(FreePlayCommand::Stop);
        }
        x += btn + metrics.gap_group;

        // 4. Free-Play toggle button
        let fp_rect = Rect::from_min_size(pos2(x, controls_y), Vec2::splat(btn));
        let fp_tip = if is_free_play {
            "Free-Play (on) — click to lock to DAW Sync"
        } else {
            "Free-Play (off) — DAW Sync active; click to enable manual playback"
        };
        let fp_resp = ui
            .interact(
                fp_rect,
                ui.make_persistent_id("vp_freeplay_btn"),
                Sense::click(),
            )
            .on_hover_text(fp_tip);
        if fp_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let (fp_bg, fp_fg) = if is_free_play {
            (
                hover_brighten(TOGGLE_ON_BG, fp_resp.hovered()),
                TOGGLE_ON_FG,
            )
        } else {
            (
                hover_brighten(BTN_NEUTRAL, fp_resp.hovered()),
                TEXT_SECONDARY,
            )
        };
        ui.painter()
            .rect_filled(fp_rect, sq_radius, with_alpha(fp_bg, alpha));
        paint_freeplay_icon(ui, fp_rect.center(), icon_scale, with_alpha(fp_fg, alpha));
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
        x += btn + metrics.gap_tight;

        // 5. Loop toggle button
        let loop_rect = Rect::from_min_size(pos2(x, controls_y), Vec2::splat(btn));
        let loop_enabled = self.shared.params.free_play_loop.value();
        let loop_tip = if loop_enabled {
            "Loop (on)"
        } else {
            "Loop (off)"
        };
        let loop_resp = ui
            .interact(
                loop_rect,
                ui.make_persistent_id("vp_loop_btn"),
                Sense::click(),
            )
            .on_hover_text(loop_tip);
        if loop_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let (loop_bg, loop_fg) = if loop_enabled {
            (
                hover_brighten(TOGGLE_ON_BG, loop_resp.hovered()),
                TOGGLE_ON_FG,
            )
        } else {
            (
                hover_brighten(BTN_NEUTRAL, loop_resp.hovered()),
                TEXT_SECONDARY,
            )
        };
        ui.painter()
            .rect_filled(loop_rect, sq_radius, with_alpha(loop_bg, alpha));
        paint_loop_icon(
            ui,
            loop_rect.center(),
            icon_scale,
            with_alpha(loop_fg, alpha),
        );
        if loop_resp.clicked() {
            setter.begin_set_parameter(&self.shared.params.free_play_loop);
            setter.set_parameter(&self.shared.params.free_play_loop, !loop_enabled);
            setter.end_set_parameter(&self.shared.params.free_play_loop);
        }

        // --- Right side: Mute button + Rotary Volume Knob ---
        let knob_rect = Rect::from_min_size(pos2(inner_right - btn, controls_y), Vec2::splat(btn));
        let mute_rect = Rect::from_min_size(
            pos2(knob_rect.left() - metrics.gap_tight - btn, controls_y),
            Vec2::splat(btn),
        );

        let muted = self.shared.params.video_mute.value();
        let mute_resp = ui
            .interact(
                mute_rect,
                ui.make_persistent_id("vp_mute_btn"),
                Sense::click(),
            )
            .on_hover_text(if muted { "Unmute (Muted)" } else { "Mute" });
        if mute_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            ui.painter()
                .rect_filled(mute_rect, sq_radius, with_alpha(BTN_NEUTRAL, alpha * 0.65));
        }
        paint_mute_icon(ui, mute_rect.center(), icon_scale, muted, alpha);
        if mute_resp.clicked() {
            setter.begin_set_parameter(&self.shared.params.video_mute);
            setter.set_parameter(&self.shared.params.video_mute, !muted);
            setter.end_set_parameter(&self.shared.params.video_mute);
        }

        self.render_volume_knob(ui, knob_rect, muted, alpha, metrics, setter);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_seek_bar(
        &mut self,
        ui: &mut Ui,
        track_outer: Rect,
        is_free_play: bool,
        display_pos: f64,
        duration_sec: f64,
        alpha: f32,
        metrics: &ControlMetrics,
        compact_time_tip: Option<String>,
    ) {
        let interactive = is_free_play && duration_sec > 0.0;
        let resp = ui.interact(
            track_outer,
            ui.make_persistent_id("vp_seek_bar"),
            Sense::click_and_drag(),
        );

        let thumb_base = if metrics.btn >= 32.0 {
            5.5_f32
        } else {
            4.5_f32
        };
        let rail_half_h = if metrics.btn >= 32.0 {
            1.75_f32
        } else {
            1.5_f32
        };
        let rail_left = track_outer.left() + thumb_base;
        let rail_right = (track_outer.right() - thumb_base).max(rail_left + 1.0);
        let rail_width = rail_right - rail_left;
        let center_y = track_outer.center().y;

        if interactive {
            if resp.hovered() || resp.dragged() {
                ui.ctx().set_cursor_icon(if self.scrubbing {
                    CursorIcon::Grabbing
                } else {
                    CursorIcon::PointingHand
                });
            }

            if (resp.clicked() || resp.drag_started() || resp.dragged())
                && let Some(pointer) = resp.interact_pointer_pos()
            {
                let pct = ((pointer.x - rail_left) / rail_width).clamp(0.0, 1.0);
                let target_sec = f64::from(pct) * duration_sec;
                self.free_play_scrub_sec = target_sec;
                self.scrubbing = resp.dragged();
                if resp.clicked()
                    || (target_sec - self.last_sent_scrub_sec).abs() >= SCRUB_SEEK_MIN_STEP_SEC
                {
                    self.last_sent_scrub_sec = target_sec;
                    self.shared
                        .send_free_play_command(FreePlayCommand::Seek(Seconds::clamped(
                            target_sec,
                        )));
                }
            }

            if resp.drag_stopped() {
                self.scrubbing = false;
                let target_sec = self.free_play_scrub_sec.clamp(0.0, duration_sec);
                self.last_sent_scrub_sec = target_sec;
                self.shared
                    .send_free_play_command(FreePlayCommand::Seek(Seconds::clamped(target_sec)));
            }
            if let Some(time_tip) = compact_time_tip {
                resp.clone().on_hover_text(time_tip);
            }
        } else if !is_free_play && duration_sec > 0.0 {
            let tip = match compact_time_tip {
                Some(t) => format!("{t}  ·  DAW Sync active (enable Free-Play to scrub)"),
                None => "Timeline follows DAW transport — enable Free-Play to scrub".to_string(),
            };
            resp.clone().on_hover_text(tip);
        } else if let Some(time_tip) = compact_time_tip {
            resp.clone().on_hover_text(time_tip);
        }

        let live_pos = if interactive && self.scrubbing {
            self.free_play_scrub_sec.clamp(0.0, duration_sec)
        } else {
            display_pos
        };
        let frac = if duration_sec > 0.0 {
            (live_pos / duration_sec).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let thumb_x = rail_left + rail_width * frac;

        let rail_rect = Rect::from_min_max(
            pos2(rail_left, center_y - rail_half_h),
            pos2(rail_right, center_y + rail_half_h),
        );
        let painter = ui.painter();
        painter.rect_filled(
            rail_rect,
            CornerRadius::same(2),
            with_alpha(TRACK_BG, alpha),
        );

        if frac > 0.0 {
            let fill_rect = Rect::from_min_max(
                pos2(rail_left, center_y - rail_half_h),
                pos2(thumb_x.max(rail_left), center_y + rail_half_h),
            );
            painter.rect_filled(
                fill_rect,
                CornerRadius::same(2),
                with_alpha(ACCENT_ORANGE, alpha),
            );
        }

        let thumb_radius = if interactive && (resp.hovered() || resp.dragged()) {
            thumb_base + 1.0
        } else {
            thumb_base
        };
        let thumb_color = if duration_sec > 0.0 {
            hover_brighten(
                ACCENT_ORANGE,
                interactive && (resp.hovered() || resp.dragged()),
            )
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
        let tip = if muted {
            format!("Volume {param} (Muted)")
        } else {
            format!("Volume {param}")
        };
        let resp = ui
            .interact(
                rect,
                ui.make_persistent_id("vp_volume_knob"),
                Sense::click_and_drag(),
            )
            .on_hover_text(tip);

        let mut norm = param.modulated_normalized_value().clamp(0.0, 1.0);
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
                }
            }
        }

        if resp.hovered() || self.knob_dragging {
            ui.ctx().set_cursor_icon(if self.knob_dragging {
                CursorIcon::ResizeVertical
            } else {
                CursorIcon::PointingHand
            });
        }

        let c = rect.center();
        let arc_r = metrics.knob_arc_r;
        let dial_r = metrics.knob_dial_r;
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
            Stroke::new(arc_stroke, with_alpha(TRACK_BG, alpha)),
        );
        if norm > 0.005 {
            let active_arc = if muted {
                BTN_DISABLED_FG
            } else {
                TEXT_SECONDARY
            };
            let segs = ((norm * 24.0).ceil() as usize).max(2);
            paint_arc(
                ui,
                c,
                arc_r,
                start_angle,
                value_angle,
                segs,
                Stroke::new(arc_stroke, with_alpha(active_arc, alpha)),
            );
        }

        let dial_color = hover_brighten(BTN_NEUTRAL, resp.hovered() || self.knob_dragging);
        ui.painter()
            .circle_filled(c, dial_r, with_alpha(dial_color, alpha));

        let dir = Vec2::new(value_angle.cos(), value_angle.sin());
        ui.painter().line_segment(
            [c + dir * (dial_r * 0.35), c + dir * (dial_r * 0.90)],
            Stroke::new(
                (1.6 * metrics.icon_scale()).max(1.25),
                with_alpha(TEXT_PRIMARY, alpha),
            ),
        );
    }
}

impl NiceEguiApp for VideoPlayerApp {
    fn build(
        &mut self,
        egui_ctx: egui::Context,
        nice_gui_ctx: GuiContext,
        frame: &mut Frame,
    ) -> Result<(), HandlerError> {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = BG_CANVAS;
        visuals.window_fill = TOOLTIP_BG;
        visuals.window_stroke = Stroke::new(1.0, BTN_NEUTRAL);
        visuals.window_corner_radius = CornerRadius::same(6);
        egui_ctx.set_visuals(visuals);
        frame.set_clear_color(egui::Rgba::from_rgb(0.125, 0.149, 0.169));

        self.drop_target = None;
        self.texture = None;
        self.egui_ctx = None;
        self.gui_context = None;
        self.last_uploaded_gen = 0;
        self.last_viewport_hint = (0, 0);
        self.pending_viewport_hint = None;
        self.knob_dragging = false;
        self.scrubbing = false;
        self.overlay_alpha = 1.0;
        self.last_overlay_tick = None;
        self.applied_size_restore_gen = self.shared.params.editor_size.restore_gen();
        let (w, h) = self.shared.params.editor_size.get();
        self.initial_logical_size = Vec2::new(w, h);
        self.host_size_sync = HostSizeSync::CheckParent;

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
            self.host_size_sync = HostSizeSync::Idle;
            let (w, h) = self.shared.params.editor_size.get();
            self.initial_logical_size = Vec2::new(w, h);
            ui.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(w, h)));
        } else {
            self.sync_host_window_size(ui, frame);
        }

        let status = self.shared.media_status();
        self.handle_keyboard(ui, frame, &status);

        let ctx_clone = ui.ctx().clone();
        self.pull_and_upload_frame(&ctx_clone, &status);
        self.update_overlay_alpha(ui, &status);

        // Keep `CentralPanel::default()` outer margin seamlessly matching the canvas.
        let panel_bg = if self.texture.is_some() {
            BG_VIDEO
        } else {
            BG_CANVAS
        };
        ui.style_mut().visuals.panel_fill = panel_bg;

        if self.shared.playback_target.is_playing() {
            ui.ctx().request_repaint_after(PLAYHEAD_REFRESH_INTERVAL);
        }

        let Some(gui_ctx) = self.gui_context.clone() else {
            return;
        };
        let setter = gui_ctx.param_setter();

        ResizableWindow::new("video_player_root")
            .min_size(Vec2::new(MIN_EDITOR_WIDTH, MIN_EDITOR_HEIGHT))
            .show(ui, |ui| {
                let root_rect = ui.max_rect();
                let metrics = ControlMetrics::for_width(root_rect.width());
                self.render_video_canvas(ui, root_rect, &status, &metrics);
                self.render_top_overlay(ui, root_rect, &status, &metrics);
                self.render_bottom_overlay(ui, root_rect, &status, &metrics, &setter);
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
        self.drop_target = None;
        self.texture = None;
        self.egui_ctx = None;
        self.gui_context = None;
        self.pending_viewport_hint = None;
        self.knob_dragging = false;
        self.scrubbing = false;
        self.host_size_sync = HostSizeSync::Idle;
    }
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
    let closed = vec![
        pos2(center.x - 6.0 * s, center.y + 4.0 * s),
        pos2(center.x - 6.0 * s, center.y - 4.0 * s),
        pos2(center.x - 2.0 * s, center.y - 4.0 * s),
        pos2(center.x, center.y - 2.0 * s),
        pos2(center.x + 6.0 * s, center.y - 2.0 * s),
        pos2(center.x + 6.0 * s, center.y + 4.0 * s),
        pos2(center.x - 6.0 * s, center.y + 4.0 * s),
    ];
    ui.painter().add(Shape::Path(PathShape::line(
        closed,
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
    let sq = Rect::from_center_size(center, Vec2::splat(8.0 * scale));
    ui.painter().rect_filled(sq, CornerRadius::same(2), color);
}

fn paint_freeplay_icon(ui: &Ui, center: egui::Pos2, scale: f32, color: Color32) {
    let s = scale;
    ui.painter()
        .circle_stroke(center, 6.2 * s, Stroke::new((1.4 * s).max(1.1), color));
    ui.painter().add(Shape::convex_polygon(
        vec![
            pos2(center.x - 1.5 * s, center.y - 2.6 * s),
            pos2(center.x + 2.6 * s, center.y),
            pos2(center.x - 1.5 * s, center.y + 2.6 * s),
        ],
        color,
        Stroke::NONE,
    ));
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
    ui.painter().add(Shape::convex_polygon(
        vec![
            pos2(origin.x - 4.2 * s, origin.y - 1.8 * s),
            pos2(origin.x - 1.6 * s, origin.y - 1.8 * s),
            pos2(origin.x + 1.6 * s, origin.y - 4.4 * s),
            pos2(origin.x + 1.6 * s, origin.y + 4.4 * s),
            pos2(origin.x - 1.6 * s, origin.y + 1.8 * s),
            pos2(origin.x - 4.2 * s, origin.y + 1.8 * s),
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
    let total_ms = (clamped * 1000.0).round() as u64;
    let mins = total_ms / 60_000;
    let secs = (total_ms / 1_000) % 60;
    let ms = total_ms % 1_000;
    format!("{mins:02}:{secs:02}.{ms:03}")
}
