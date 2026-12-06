use std::sync::Arc;

use baseview::{WindowContext, dpi::PhysicalSize};
use egui::FullOutput;
use egui_wgpu::{
    RenderState, RendererOptions, ScreenDescriptor, WgpuError,
    wgpu::{
        Color, CommandEncoderDescriptor, Extent3d, RenderPassColorAttachment, RenderPassDescriptor,
        Surface, SurfaceConfiguration, TextureDescriptor, TextureDimension, TextureUsages,
        TextureView, TextureViewDescriptor,
    },
};

#[cfg(all(feature = "log", not(feature = "tracing")))]
use log::error;
#[cfg(feature = "tracing")]
use tracing::error;

pub use egui_wgpu::WgpuConfiguration;

#[derive(Debug, Clone)]
pub struct GraphicsConfig {
    /// Controls whether to apply dithering to minimize banding artifacts.
    ///
    /// Dithering assumes an sRGB output and thus will apply noise to any input value that lies between
    /// two 8bit values after applying the sRGB OETF function, i.e. if it's not a whole 8bit value in "gamma space".
    /// This means that only inputs from texture interpolation and vertex colors should be affected in practice.
    ///
    /// Defaults to true.
    pub dithering: bool,

    /// Configures wgpu instance/device/adapter/surface creation and renderloop.
    pub wgpu_options: WgpuConfiguration,

    /// Additional options for the wgpu renderer.
    pub renderer_options: RendererOptions,
}

impl Default for GraphicsConfig {
    fn default() -> Self {
        Self {
            dithering: true,
            wgpu_options: Default::default(),
            renderer_options: Default::default(),
        }
    }
}

pub struct Renderer {
    render_state: Arc<RenderState>,
    instance: wgpu::Instance,
    surface: Surface<'static>,
    config: GraphicsConfig,
    msaa_texture_view: Option<TextureView>,
    msaa_samples: u32,
    present_mode: wgpu::PresentMode,
    width: u32,
    height: u32,
}

impl Renderer {
    pub fn new(window: WindowContext, config: GraphicsConfig) -> Result<Self, WgpuError> {
        let instance = match &config.wgpu_options.wgpu_setup {
            egui_wgpu::WgpuSetup::Existing(existing) => existing.instance.clone(),
            egui_wgpu::WgpuSetup::CreateNew(create_new) => {
                let mut desc = wgpu::InstanceDescriptor::new_with_display_handle(Box::new(
                    window.platform_handle(),
                ));
                desc.backends = create_new.instance_descriptor.backends;
                desc.flags = create_new.instance_descriptor.flags;
                desc.backend_options = create_new.instance_descriptor.backend_options.clone();
                desc.memory_budget_thresholds =
                    create_new.instance_descriptor.memory_budget_thresholds;
                wgpu::Instance::new(desc)
            }
        };

        let surface = instance.create_surface(window.platform_handle())?;

        let msaa_samples = config.renderer_options.msaa_samples;

        let state = Arc::new(
            if let egui_wgpu::WgpuSetup::Existing(existing) = &config.wgpu_options.wgpu_setup {
                let surface_formats = surface.get_capabilities(&existing.adapter).formats;
                let target_format = egui_wgpu::preferred_framebuffer_format(&surface_formats)?;
                let renderer = egui_wgpu::Renderer::new(
                    &existing.device,
                    target_format,
                    config.renderer_options,
                );
                RenderState {
                    adapter: existing.adapter.clone(),
                    #[cfg(not(target_arch = "wasm32"))]
                    available_adapters: Vec::new(),
                    instance: existing.instance.clone(),
                    device: existing.device.clone(),
                    queue: existing.queue.clone(),
                    target_format,
                    renderer: Arc::new(egui::mutex::RwLock::new(renderer)),
                }
            } else {
                pollster::block_on(RenderState::create(
                    &config.wgpu_options,
                    &instance,
                    Some(&surface),
                    config.renderer_options,
                ))?
            },
        );

        let instance = state.instance.clone();
        let present_modes = surface.get_capabilities(&state.adapter).present_modes;
        let present_mode = match config.wgpu_options.surface.present_mode {
            wgpu::PresentMode::Mailbox if !present_modes.contains(&wgpu::PresentMode::Mailbox) => {
                wgpu::PresentMode::AutoVsync
            }
            wgpu::PresentMode::Immediate
                if !present_modes.contains(&wgpu::PresentMode::Immediate) =>
            {
                wgpu::PresentMode::AutoNoVsync
            }
            wgpu::PresentMode::FifoRelaxed
                if !present_modes.contains(&wgpu::PresentMode::FifoRelaxed) =>
            {
                wgpu::PresentMode::AutoVsync
            }
            mode => mode,
        };
        Ok(Self {
            render_state: state,
            instance,
            surface,
            config,
            msaa_texture_view: None,
            msaa_samples,
            present_mode,
            width: 0,
            height: 0,
        })
    }

    pub fn max_texture_side(&self) -> usize {
        self.render_state
            .as_ref()
            .device
            .limits()
            .max_texture_dimension_2d as usize
    }

    pub fn render_state(&self) -> &Arc<RenderState> {
        &self.render_state
    }

    fn clamped_extent(&self, width: u32, height: u32) -> (u32, u32) {
        let max_dim = self
            .render_state
            .device
            .limits()
            .max_texture_dimension_2d
            .max(1);
        (width.clamp(1, max_dim), height.clamp(1, max_dim))
    }

    fn configure_surface(&self, width: u32, height: u32) -> bool {
        let (w, h) = self.clamped_extent(width, height);
        let Some(default_cfg) = self
            .surface
            .get_default_config(&self.render_state.adapter, w, h)
        else {
            #[cfg(any(feature = "tracing", feature = "log"))]
            error!("Unsupported wgpu surface configuration for {}x{}", w, h);
            return false;
        };

        let usage = TextureUsages::RENDER_ATTACHMENT;

        let mut surf_config = SurfaceConfiguration {
            usage,
            format: self.render_state.target_format,
            present_mode: self.present_mode,
            view_formats: Vec::new(),
            ..default_cfg
        };

        if let Some(desired_maximum_frame_latency) = self
            .config
            .wgpu_options
            .surface
            .desired_maximum_frame_latency
        {
            surf_config.desired_maximum_frame_latency = desired_maximum_frame_latency;
        }

        self.surface
            .configure(&self.render_state.device, &surf_config);
        true
    }

    fn resize_and_generate_msaa_view(&mut self, width: u32, height: u32) -> bool {
        let (w, h) = self.clamped_extent(width, height);
        if !self.configure_surface(w, h) {
            return false;
        }

        let render_state = self.render_state.as_ref();

        self.width = w;
        self.height = h;

        let texture_format = render_state.target_format;

        if self.msaa_samples > 1 {
            self.msaa_texture_view = Some(
                render_state
                    .device
                    .create_texture(&TextureDescriptor {
                        label: Some("egui_msaa_texture"),
                        size: Extent3d {
                            width: w,
                            height: h,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: self.msaa_samples,
                        dimension: TextureDimension::D2,
                        format: texture_format,
                        usage: TextureUsages::RENDER_ATTACHMENT,
                        view_formats: &[],
                    })
                    .create_view(&TextureViewDescriptor::default()),
            );
        } else {
            self.msaa_texture_view = None;
        }
        true
    }

    fn flush_textures_delta(&self, full_output: &mut FullOutput) {
        if full_output.textures_delta.set.is_empty() && full_output.textures_delta.free.is_empty() {
            return;
        }
        let mut renderer = self.render_state.renderer.write();
        for (id, image_deltas) in full_output.textures_delta.set.drain() {
            for image_delta in image_deltas {
                renderer.update_texture(
                    &self.render_state.device,
                    &self.render_state.queue,
                    id,
                    &image_delta,
                );
            }
        }
        for id in full_output.textures_delta.free.drain() {
            renderer.free_texture(&id);
        }
    }

    fn acquire_surface_texture(
        &mut self,
        window: &baseview::WindowContext,
        width: u32,
        height: u32,
    ) -> Option<wgpu::SurfaceTexture> {
        match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture) => Some(texture),
            wgpu::CurrentSurfaceTexture::Suboptimal(texture) => {
                // Reconfigure immediately so live resize frames are always presented at exact size.
                drop(texture);
                if !self.configure_surface(width, height) {
                    return None;
                }
                match self.surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(tex)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => Some(tex),
                    _ => None,
                }
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                if !self.configure_surface(width, height) {
                    return None;
                }
                match self.surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(tex)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => Some(tex),
                    _ => None,
                }
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                match self.instance.create_surface(window.platform_handle()) {
                    Ok(surface) => {
                        self.surface = surface;
                    }
                    Err(_err) => {
                        #[cfg(any(feature = "tracing", feature = "log"))]
                        error!("Failed to recreate lost wgpu surface: {}", _err);
                        return None;
                    }
                }
                if !self.configure_surface(width, height) {
                    return None;
                }
                match self.surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(tex)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => Some(tex),
                    _ => None,
                }
            }
            wgpu::CurrentSurfaceTexture::Occluded | wgpu::CurrentSurfaceTexture::Timeout => None,
            wgpu::CurrentSurfaceTexture::Validation => {
                #[cfg(any(feature = "tracing", feature = "log"))]
                error!("wgpu surface validation error while acquiring texture; skipping frame");
                None
            }
        }
    }

    pub fn render(
        &mut self,
        window: &baseview::WindowContext,
        clear_color: egui::Rgba,
        physical_size: PhysicalSize<u32>,
        pixels_per_point: f32,
        egui_ctx: &mut egui::Context,
        full_output: &mut FullOutput,
    ) {
        if physical_size.width == 0 || physical_size.height == 0 {
            self.flush_textures_delta(full_output);
            return;
        }

        let (clamped_w, clamped_h) = self.clamped_extent(physical_size.width, physical_size.height);
        let needs_msaa = self.msaa_samples > 1;
        if (self.width != clamped_w
            || self.height != clamped_h
            || (needs_msaa && self.msaa_texture_view.is_none()))
            && !self.resize_and_generate_msaa_view(clamped_w, clamped_h)
        {
            self.flush_textures_delta(full_output);
            return;
        }

        let Some(output_frame) = self.acquire_surface_texture(window, clamped_w, clamped_h)
        else {
            self.flush_textures_delta(full_output);
            window.request_redraw();
            return;
        };

        let shapes = std::mem::take(&mut full_output.shapes);
        let clipped_primitives = egui_ctx.tessellate(shapes, pixels_per_point);

        let mut encoder =
            self.render_state
                .device
                .create_command_encoder(&CommandEncoderDescriptor {
                    label: Some("encoder"),
                });

        let screen_descriptor = ScreenDescriptor {
            size_in_pixels: [physical_size.width, physical_size.height],
            pixels_per_point,
        };

        let user_cmd_bufs = {
            let mut renderer = self.render_state.renderer.write();
            for (id, image_deltas) in full_output.textures_delta.set.drain() {
                for image_delta in image_deltas {
                    renderer.update_texture(
                        &self.render_state.device,
                        &self.render_state.queue,
                        id,
                        &image_delta,
                    );
                }
            }

            renderer.update_buffers(
                &self.render_state.device,
                &self.render_state.queue,
                &mut encoder,
                &clipped_primitives,
                &screen_descriptor,
            )
        };

        {
            let renderer = self.render_state.renderer.read();
            let frame_view = output_frame
                .texture
                .create_view(&TextureViewDescriptor::default());

            let (view, resolve_target) = if let Some(msaa_view) = &self.msaa_texture_view {
                (msaa_view, Some(&frame_view))
            } else {
                (&frame_view, None)
            };

            let render_pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("egui_render"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target,
                    ops: egui_wgpu::wgpu::Operations {
                        load: egui_wgpu::wgpu::LoadOp::Clear(Color {
                            r: clear_color[0] as f64,
                            g: clear_color[1] as f64,
                            b: clear_color[2] as f64,
                            a: clear_color[3] as f64,
                        }),
                        store: egui_wgpu::wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            // Forgetting the pass' lifetime means that we are no longer compile-time protected from
            // runtime errors caused by accessing the parent encoder before the render pass is dropped.
            // Since we don't pass it on to the renderer, we should be perfectly safe against this mistake here!
            renderer.render(
                &mut render_pass.forget_lifetime(),
                &clipped_primitives,
                &screen_descriptor,
            );
        }

        {
            let mut renderer = self.render_state.renderer.write();
            for id in &full_output.textures_delta.free {
                renderer.free_texture(id);
            }
        }

        let encoded = encoder.finish();

        self.render_state
            .queue
            .submit(user_cmd_bufs.into_iter().chain([encoded]));

        self.render_state.queue.present(output_frame);
    }
}
