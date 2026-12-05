//! `nice-plug-egui` (`wgpu`) resizable video viewport, transport controls, and file picker.

use crate::SharedPluginState;
use crate::drop_target::DropTargetGuard;
use crate::params::PlaybackModeParam;
use egui::{
    Align, CentralPanel, Color32, ColorImage, CornerRadius, FontId, Image, Layout, Panel,
    ProgressBar, Rect, RichText, Slider, Stroke, TextureHandle, TextureOptions, Ui, Vec2,
    load::SizedTexture,
};
use nice_plug::context::gui::GuiContext;
use nice_plug::prelude::*;
use nice_plug_egui::baseview::{HandlerError, WindowSize};
use nice_plug_egui::resizable_window::ResizableWindow;
use nice_plug_egui::widgets::ParamSlider;
use nice_plug_egui::{Frame, KeyCapture, NiceEguiApp};
use raw_window_handle::HasWindowHandle;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use video_player_media::{FrameReceiver, MediaCommand, MediaMetadata, MediaStatus};
use video_player_sync::{FreePlayCommand, Seconds};

const MIN_LOGICAL_WIDTH: f32 = 360.0;
const MIN_LOGICAL_HEIGHT: f32 = 240.0;
const VIEWPORT_HINT_HYSTERESIS_PX: i32 = 8;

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
    dismissed_error: Option<String>,
    free_play_scrub_sec: f64,
    scrubbing: bool,
    applied_size_restore_gen: u64,
}

impl VideoPlayerApp {
    /// Creates a new editor app referencing `shared`.
    pub fn new(shared: Arc<SharedPluginState>) -> Self {
        let initial_size_restore_gen = shared.params.editor_size.restore_gen();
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
            dismissed_error: None,
            free_play_scrub_sec: 0.0,
            scrubbing: false,
            applied_size_restore_gen: initial_size_restore_gen,
        }
    }

    fn pull_and_upload_frame(&mut self, ctx: &egui::Context) {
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

    fn render_top_bar(&mut self, ui: &mut Ui, status: &MediaStatus, setter: &ParamSetter<'_>) {
        Panel::top("video_player_top_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                let picker_busy = self.file_dialog_open.load(Ordering::Acquire);
                if ui
                    .add_enabled(!picker_busy, egui::Button::new("Open Video..."))
                    .clicked()
                {
                    self.spawn_file_picker();
                }

                ui.separator();

                let current_mode = self.shared.params.mode.value();
                if ui
                    .selectable_label(current_mode == PlaybackModeParam::DawSync, "DAW Sync")
                    .clicked()
                    && current_mode != PlaybackModeParam::DawSync
                {
                    setter.begin_set_parameter(&self.shared.params.mode);
                    setter.set_parameter(&self.shared.params.mode, PlaybackModeParam::DawSync);
                    setter.end_set_parameter(&self.shared.params.mode);
                }
                if ui
                    .selectable_label(current_mode == PlaybackModeParam::FreePlay, "Free-Play")
                    .clicked()
                    && current_mode != PlaybackModeParam::FreePlay
                {
                    setter.begin_set_parameter(&self.shared.params.mode);
                    setter.set_parameter(&self.shared.params.mode, PlaybackModeParam::FreePlay);
                    setter.end_set_parameter(&self.shared.params.mode);
                }

                ui.separator();

                match status {
                    MediaStatus::Empty => {
                        ui.label(RichText::new("No video loaded").weak());
                    }
                    MediaStatus::Loading { path } => {
                        let name = file_name_str(path);
                        ui.label(format!("Loading {name}..."));
                    }
                    MediaStatus::Ready { metadata } => {
                        let summary = format_metadata_summary(metadata);
                        ui.label(summary);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("Clear").clicked() {
                                self.shared.unload_video();
                            }
                        });
                    }
                    MediaStatus::Error { path, .. } => {
                        let label = path
                            .as_ref()
                            .map(|p| format!("Error: {}", file_name_str(p)))
                            .unwrap_or_else(|| "Media error".to_string());
                        ui.label(RichText::new(label).color(Color32::LIGHT_RED));
                    }
                }
            });
        });
    }

    fn render_bottom_bar(&mut self, ui: &mut Ui, status: &MediaStatus, setter: &ParamSetter<'_>) {
        let duration_sec = match status {
            MediaStatus::Ready { metadata } => metadata.duration.map_or(0.0, Seconds::as_f64),
            _ => 0.0,
        };
        let current_mode = self.shared.params.mode.value();

        Panel::bottom("video_player_bottom_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                // Right-aligned audio Gain & Mute controls so left transport stretches cleanly.
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add(
                        ParamSlider::for_param(&self.shared.params.video_gain_db, setter)
                            .with_width(96.0),
                    );
                    let muted = self.shared.params.video_mute.value();
                    let mute_text = if muted { "Muted" } else { "Mute" };
                    if ui.selectable_label(muted, mute_text).clicked() {
                        setter.begin_set_parameter(&self.shared.params.video_mute);
                        setter.set_parameter(&self.shared.params.video_mute, !muted);
                        setter.end_set_parameter(&self.shared.params.video_mute);
                    }
                    ui.separator();

                    // Fill remaining space on the left with transport + timecode readout.
                    ui.with_layout(
                        Layout::left_to_right(Align::Center),
                        |ui| match current_mode {
                            PlaybackModeParam::FreePlay => {
                                let is_playing = self.shared.free_play_playing();
                                let btn_label = if is_playing { "Pause" } else { "Play" };
                                if ui
                                    .add_enabled(duration_sec > 0.0, egui::Button::new(btn_label))
                                    .clicked()
                                {
                                    self.shared.send_free_play_command(
                                        FreePlayCommand::SetPlaying(!is_playing),
                                    );
                                }

                                let live_pos = self.shared.free_play_position_sec();
                                if !self.scrubbing {
                                    self.free_play_scrub_sec =
                                        live_pos.clamp(0.0, duration_sec.max(0.0));
                                }

                                let max_dur = duration_sec.max(0.001);
                                let slider_width = (ui.available_width() - 135.0).max(60.0);
                                ui.spacing_mut().slider_width = slider_width;
                                let resp = ui.add_enabled(
                                    duration_sec > 0.0,
                                    Slider::new(&mut self.free_play_scrub_sec, 0.0..=max_dur)
                                        .show_value(false),
                                );
                                self.scrubbing = resp.dragged();
                                if resp.changed() {
                                    self.shared.send_free_play_command(FreePlayCommand::Seek(
                                        Seconds::clamped(self.free_play_scrub_sec),
                                    ));
                                }

                                ui.monospace(format!(
                                    "{} / {}",
                                    format_time_ms(live_pos),
                                    format_time_ms(duration_sec)
                                ));
                            }
                            PlaybackModeParam::DawSync => {
                                let pos_sec = self.shared.playback_target.playhead_seconds();
                                let progress = if duration_sec > 0.0 {
                                    (pos_sec / duration_sec).clamp(0.0, 1.0) as f32
                                } else {
                                    0.0
                                };
                                let bar_width = (ui.available_width() - 135.0).max(60.0);
                                ui.add_sized(
                                    [bar_width, 14.0],
                                    ProgressBar::new(progress).desired_width(bar_width),
                                );
                                ui.monospace(format!(
                                    "{} / {}",
                                    format_time_ms(pos_sec),
                                    format_time_ms(duration_sec)
                                ));
                            }
                        },
                    );
                });
            });
        });
    }

    fn render_viewport(&mut self, ui: &mut Ui, status: &MediaStatus) {
        CentralPanel::no_frame().show(ui, |ui| {
            if let MediaStatus::Error { message, .. } = status
                && self.dismissed_error.as_deref() != Some(message.as_str())
            {
                let msg = message.clone();
                egui::Frame::NONE
                    .fill(Color32::from_rgb(90, 24, 24))
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&msg).color(Color32::WHITE));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.small_button("Dismiss").clicked() {
                                    self.dismissed_error = Some(msg);
                                }
                            });
                        });
                    });
            } else if !matches!(status, MediaStatus::Error { .. }) {
                self.dismissed_error = None;
            }

            let avail = ui.available_rect_before_wrap();
            ui.painter()
                .rect_filled(avail, 0.0, Color32::from_rgb(12, 12, 14));

            let ppp = ui.pixels_per_point();
            let phys_w = (avail.width() * ppp).round().max(64.0) as u32;
            let phys_h = (avail.height() * ppp).round().max(64.0) as u32;
            let dw = (phys_w as i32 - self.last_viewport_hint.0 as i32).abs();
            let dh = (phys_h as i32 - self.last_viewport_hint.1 as i32).abs();
            if dw > VIEWPORT_HINT_HYSTERESIS_PX || dh > VIEWPORT_HINT_HYSTERESIS_PX {
                self.last_viewport_hint = (phys_w, phys_h);
                self.shared
                    .send_media_command(MediaCommand::SetViewportHint {
                        width: phys_w,
                        height: phys_h,
                    });
            }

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
                let fitted = fit_aspect_rect(avail, aspect);
                Image::new(SizedTexture::new(tex.id(), fitted.size())).paint_at(ui, fitted);
            } else {
                let inner = avail.shrink(24.0);
                if inner.width() > 40.0 && inner.height() > 40.0 {
                    ui.painter().rect_stroke(
                        inner,
                        CornerRadius::same(8),
                        Stroke::new(1.5, Color32::from_gray(72)),
                        egui::StrokeKind::Inside,
                    );
                }
                let prompt = match status {
                    MediaStatus::Loading { path } => {
                        format!("Loading {}...", file_name_str(path))
                    }
                    _ => "Drop a video file here or click Open Video...".to_string(),
                };
                ui.painter().text(
                    avail.center(),
                    egui::Align2::CENTER_CENTER,
                    prompt,
                    FontId::proportional(15.0),
                    Color32::from_gray(180),
                );
            }
        });
    }
}

impl NiceEguiApp for VideoPlayerApp {
    fn build(
        &mut self,
        egui_ctx: egui::Context,
        nice_gui_ctx: GuiContext,
        frame: &mut Frame,
    ) -> Result<(), HandlerError> {
        egui_ctx.set_visuals(egui::Visuals::dark());
        frame.set_clear_color(egui::Rgba::from_rgb(0.06, 0.06, 0.07));

        self.drop_target = None;
        self.texture = None;
        self.egui_ctx = None;
        self.gui_context = None;
        self.last_uploaded_gen = 0;
        self.last_viewport_hint = (0, 0);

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
        if ui.ctx().text_edit_focused() {
            frame.set_key_capture(KeyCapture::CaptureAll);
        } else {
            frame.set_key_capture(KeyCapture::IgnoreAll);
        }

        let size_gen = self.shared.params.editor_size.restore_gen();
        if size_gen != self.applied_size_restore_gen {
            self.applied_size_restore_gen = size_gen;
            let (w, h) = self.shared.params.editor_size.get();
            ui.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(w, h)));
        }

        let ctx_clone = ui.ctx().clone();
        self.pull_and_upload_frame(&ctx_clone);

        let Some(gui_ctx) = self.gui_context.clone() else {
            return;
        };
        let setter = gui_ctx.param_setter();
        let status = self.shared.media_status();

        ResizableWindow::new("video_player_root")
            .min_size(Vec2::new(MIN_LOGICAL_WIDTH, MIN_LOGICAL_HEIGHT))
            .show(ui, |ui| {
                self.render_top_bar(ui, &status, &setter);
                self.render_bottom_bar(ui, &status, &setter);
                self.render_viewport(ui, &status);
            });
    }

    fn resized(&mut self, new_size: WindowSize) {
        self.shared.params.editor_size.set_local(
            new_size.logical.width as f32,
            new_size.logical.height as f32,
        );
    }

    fn editor_closed(&mut self) {
        self.drop_target = None;
        self.texture = None;
        self.egui_ctx = None;
        self.gui_context = None;
    }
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

fn format_metadata_summary(meta: &MediaMetadata) -> String {
    let name = file_name_str(&meta.path);
    if meta.fps > 0.0 {
        format!(
            "{name}  •  {}x{}  •  {:.2} fps  •  {}",
            meta.width, meta.height, meta.fps, meta.video_codec
        )
    } else {
        format!(
            "{name}  •  {}x{}  •  {}",
            meta.width, meta.height, meta.video_codec
        )
    }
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
