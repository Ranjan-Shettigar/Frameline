//! GPU YUV-to-RGB color conversion and native `egui::TextureId` presenter on `wgpu`.
//!
//! Converts planar/semi-planar CPU frames (`NV12`, `YUV420P`, `P010`) into a persistent
//! `Rgba8Unorm` `wgpu::Texture` registered once per editor `egui_wgpu::Renderer`. Frames that
//! already fell back to `VideoPixelFormat::Rgba8` (e.g. 4:2:2/4:4:4/alpha or dimensions exceeding
//! `device.limits().max_texture_dimension_2d`) are uploaded directly into the same `Rgba8Unorm`
//! target without creating a second egui texture.

use egui::TextureId;
use egui_wgpu::{RenderState, wgpu};
use std::num::NonZeroU64;
use video_player_media::{DecodedFrame, VideoColorRange, VideoColorSpace, VideoPixelFormat};

const YUV_TO_RGB_WGSL: &str = r#"
struct YuvUniforms {
    // (y_scale, y_offset, c_scale, c_offset)
    range_params: vec4<f32>,
    // (r_cr, g_cb, g_cr, b_cb)
    matrix_params: vec4<f32>,
    // (visible_w, visible_h, chroma_w, chroma_h)
    dim_params: vec4<f32>,
};

@group(0) @binding(0) var tex_y: texture_2d<f32>;
@group(0) @binding(1) var tex_u: texture_2d<f32>;
@group(0) @binding(2) var tex_v: texture_2d<f32>;
@group(0) @binding(3) var lin_sampler: sampler;
@group(0) @binding(4) var<uniform> u: YuvUniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    let x = f32((idx << 1u) & 2u);
    let y = f32(idx & 2u);
    var out: VsOut;
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    out.uv = vec2<f32>(x, y);
    return out;
}

fn clamped_chroma_uv(uv: vec2<f32>) -> vec2<f32> {
    let vis = u.dim_params.xy;
    let csize = u.dim_params.zw;
    let chroma_pos = clamp(uv * vis * 0.5, vec2<f32>(0.5), max(csize - vec2<f32>(0.5), vec2<f32>(0.5)));
    return chroma_pos / csize;
}

fn convert_yuv_to_rgba(y_raw: f32, u_raw: f32, v_raw: f32) -> vec4<f32> {
    let y = y_raw * u.range_params.x + u.range_params.y;
    let cb = u_raw * u.range_params.z + u.range_params.w;
    let cr = v_raw * u.range_params.z + u.range_params.w;
    let r = y + u.matrix_params.x * cr;
    let g = y - u.matrix_params.y * cb - u.matrix_params.z * cr;
    let b = y + u.matrix_params.w * cb;
    return vec4<f32>(clamp(vec3<f32>(r, g, b), vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}

@fragment
fn fs_nv12(in: VsOut) -> @location(0) vec4<f32> {
    let y_uv = clamp(in.uv, vec2<f32>(0.5) / u.dim_params.xy, vec2<f32>(1.0) - vec2<f32>(0.5) / u.dim_params.xy);
    let c_uv = clamped_chroma_uv(in.uv);
    let y_raw = textureSample(tex_y, lin_sampler, y_uv).r;
    let uv_raw = textureSample(tex_u, lin_sampler, c_uv).rg;
    return convert_yuv_to_rgba(y_raw, uv_raw.x, uv_raw.y);
}

@fragment
fn fs_yuv420p(in: VsOut) -> @location(0) vec4<f32> {
    let y_uv = clamp(in.uv, vec2<f32>(0.5) / u.dim_params.xy, vec2<f32>(1.0) - vec2<f32>(0.5) / u.dim_params.xy);
    let c_uv = clamped_chroma_uv(in.uv);
    let y_raw = textureSample(tex_y, lin_sampler, y_uv).r;
    let u_raw = textureSample(tex_u, lin_sampler, c_uv).r;
    let v_raw = textureSample(tex_v, lin_sampler, c_uv).r;
    return convert_yuv_to_rgba(y_raw, u_raw, v_raw);
}
"#;

const P010_UINT_WGSL: &str = r#"
struct YuvUniforms {
    range_params: vec4<f32>,
    matrix_params: vec4<f32>,
    dim_params: vec4<f32>,
};

@group(0) @binding(0) var tex_y_u16: texture_2d<u32>;
@group(0) @binding(1) var tex_uv_u16: texture_2d<u32>;
@group(0) @binding(2) var<uniform> u: YuvUniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    let x = f32((idx << 1u) & 2u);
    let y = f32(idx & 2u);
    var out: VsOut;
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    out.uv = vec2<f32>(x, y);
    return out;
}

@fragment
fn fs_p010_uint(in: VsOut) -> @location(0) vec4<f32> {
    let vis_max = vec2<i32>(max(vec2<i32>(u.dim_params.xy) - vec2<i32>(1), vec2<i32>(0)));
    let px = clamp(vec2<i32>(floor(in.uv * u.dim_params.xy)), vec2<i32>(0), vis_max);
    let y10 = f32(textureLoad(tex_y_u16, px, 0).r >> 6u);

    let cmax = vec2<i32>(max(vec2<i32>(u.dim_params.zw) - vec2<i32>(1), vec2<i32>(0)));
    let cpos = in.uv * u.dim_params.xy * 0.5 - vec2<f32>(0.5);
    let c0 = clamp(vec2<i32>(floor(cpos)), vec2<i32>(0), cmax);
    let c1 = clamp(c0 + vec2<i32>(1), vec2<i32>(0), cmax);
    let frac = clamp(cpos - vec2<f32>(c0), vec2<f32>(0.0), vec2<f32>(1.0));

    let s00 = vec2<f32>(textureLoad(tex_uv_u16, vec2<i32>(c0.x, c0.y), 0).rg >> vec2<u32>(6u));
    let s10 = vec2<f32>(textureLoad(tex_uv_u16, vec2<i32>(c1.x, c0.y), 0).rg >> vec2<u32>(6u));
    let s01 = vec2<f32>(textureLoad(tex_uv_u16, vec2<i32>(c0.x, c1.y), 0).rg >> vec2<u32>(6u));
    let s11 = vec2<f32>(textureLoad(tex_uv_u16, vec2<i32>(c1.x, c1.y), 0).rg >> vec2<u32>(6u));
    let uv10 = mix(mix(s00, s10, frac.x), mix(s01, s11, frac.x), frac.y);

    let y = y10 * u.range_params.x + u.range_params.y;
    let cb = uv10.x * u.range_params.z + u.range_params.w;
    let cr = uv10.y * u.range_params.z + u.range_params.w;
    let r = y + u.matrix_params.x * cr;
    let g = y - u.matrix_params.y * cb - u.matrix_params.z * cr;
    let b = y + u.matrix_params.w * cb;
    return vec4<f32>(clamp(vec3<f32>(r, g, b), vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UploadMode {
    Nv12,
    Yuv420p,
    P010Unorm,
    P010Uint,
}

impl UploadMode {
    fn from_format(format: VideoPixelFormat, supports_16bit_norm: bool) -> Option<Self> {
        match format {
            VideoPixelFormat::Rgba8 => None,
            VideoPixelFormat::Nv12 => Some(Self::Nv12),
            VideoPixelFormat::Yuv420p => Some(Self::Yuv420p),
            VideoPixelFormat::P010 => Some(if supports_16bit_norm {
                Self::P010Unorm
            } else {
                Self::P010Uint
            }),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PlaneTextureSpec {
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
}

struct ReusableTexture {
    spec: PlaneTextureSpec,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

impl ReusableTexture {
    fn ensure<'a>(
        slot: &'a mut Option<Self>,
        device: &wgpu::Device,
        label: &str,
        spec: PlaneTextureSpec,
        usage: wgpu::TextureUsages,
    ) -> (&'a Self, bool) {
        let needs_recreate = slot.as_ref().is_none_or(|cur| {
            cur.spec.width != spec.width
                || cur.spec.height != spec.height
                || cur.spec.format != spec.format
        });
        if needs_recreate {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: spec.width.max(1),
                    height: spec.height.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: spec.format,
                usage,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            *slot = Some(Self {
                spec,
                texture,
                view,
            });
        }
        (
            slot.as_ref().expect("reusable texture populated"),
            needs_recreate,
        )
    }
}

/// Manages reusable YUV plane textures, WGSL color-conversion pipelines, and the persistent
/// `Rgba8Unorm` output texture registered with the active `egui_wgpu::Renderer`.
pub struct GpuVideoPresenter {
    supports_16bit_norm: bool,
    max_texture_dim: u32,

    unorm_shader: Option<wgpu::ShaderModule>,
    unorm_bind_group_layout: wgpu::BindGroupLayout,
    unorm_pipeline_layout: wgpu::PipelineLayout,
    pipeline_nv12: Option<wgpu::RenderPipeline>,
    pipeline_yuv420p: Option<wgpu::RenderPipeline>,

    p010_uint_shader: Option<wgpu::ShaderModule>,
    p010_uint_bind_group_layout: wgpu::BindGroupLayout,
    p010_uint_pipeline_layout: wgpu::PipelineLayout,
    pipeline_p010_uint: Option<wgpu::RenderPipeline>,

    linear_sampler: wgpu::Sampler,
    uniform_buffer: wgpu::Buffer,
    dummy_r8_view: wgpu::TextureView,

    plane_y: Option<ReusableTexture>,
    plane_u: Option<ReusableTexture>,
    plane_v: Option<ReusableTexture>,
    plane_version: u64,
    cached_bind_group: Option<(UploadMode, u64, wgpu::BindGroup)>,

    output_target: Option<ReusableTexture>,
    registered_id: Option<TextureId>,
    last_uploaded_gen: u64,
    last_size: (u32, u32),
}

impl GpuVideoPresenter {
    /// Initializes GPU bind group layouts, sampler, and uniform buffer against `render_state`.
    #[must_use]
    pub fn new(render_state: &RenderState) -> Self {
        let device = &render_state.device;
        let supports_16bit_norm = device
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM);
        let max_texture_dim = device.limits().max_texture_dimension_2d;

        let unorm_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("frameline_yuv_unorm_bgl"),
                entries: &[
                    bgl_texture_entry(0, wgpu::TextureSampleType::Float { filterable: true }),
                    bgl_texture_entry(1, wgpu::TextureSampleType::Float { filterable: true }),
                    bgl_texture_entry(2, wgpu::TextureSampleType::Float { filterable: true }),
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                    bgl_uniform_entry(4),
                ],
            });
        let unorm_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("frameline_yuv_unorm_pl"),
                bind_group_layouts: &[Some(&unorm_bind_group_layout)],
                immediate_size: 0,
            });

        let p010_uint_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("frameline_p010_uint_bgl"),
                entries: &[
                    bgl_texture_entry(0, wgpu::TextureSampleType::Uint),
                    bgl_texture_entry(1, wgpu::TextureSampleType::Uint),
                    bgl_uniform_entry(2),
                ],
            });
        let p010_uint_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("frameline_p010_uint_pl"),
                bind_group_layouts: &[Some(&p010_uint_bind_group_layout)],
                immediate_size: 0,
            });

        let linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("frameline_yuv_linear_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("frameline_yuv_uniforms"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let dummy_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("frameline_yuv_dummy_plane"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let dummy_r8_view = dummy_tex.create_view(&wgpu::TextureViewDescriptor::default());

        Self {
            supports_16bit_norm,
            max_texture_dim,
            unorm_shader: None,
            unorm_bind_group_layout,
            unorm_pipeline_layout,
            pipeline_nv12: None,
            pipeline_yuv420p: None,
            p010_uint_shader: None,
            p010_uint_bind_group_layout,
            p010_uint_pipeline_layout,
            pipeline_p010_uint: None,
            linear_sampler,
            uniform_buffer,
            dummy_r8_view,
            plane_y: None,
            plane_u: None,
            plane_v: None,
            plane_version: 0,
            cached_bind_group: None,
            output_target: None,
            registered_id: None,
            last_uploaded_gen: 0,
            last_size: (0, 0),
        }
    }

    /// Returns the device's `max_texture_dimension_2d` limit.
    #[must_use]
    pub const fn max_texture_dim(&self) -> u32 {
        self.max_texture_dim
    }

    /// Returns `(TextureId, (width, height))` if a video frame is currently registered.
    #[must_use]
    pub fn current_texture(&self) -> Option<(TextureId, (u32, u32))> {
        self.registered_id
            .filter(|_| self.last_size.0 > 0 && self.last_size.1 > 0)
            .map(|id| (id, self.last_size))
    }

    /// Releases the registered `egui::TextureId` and GPU textures cleanly.
    pub fn clear(&mut self, render_state: &RenderState) {
        if let Some(id) = self.registered_id.take() {
            render_state.renderer.write().free_texture(&id);
        }
        self.output_target = None;
        self.plane_y = None;
        self.plane_u = None;
        self.plane_v = None;
        self.plane_version = 0;
        self.cached_bind_group = None;
        self.last_uploaded_gen = 0;
        self.last_size = (0, 0);
    }

    /// Uploads `frame` (if newer than `last_uploaded_gen`) and runs GPU conversion when planar.
    ///
    /// Returns the active `(TextureId, (width, height))` for rendering inside `egui`.
    pub fn present_frame(
        &mut self,
        render_state: &RenderState,
        frame: &DecodedFrame,
    ) -> Option<(TextureId, (u32, u32))> {
        if frame.width == 0 || frame.height == 0 {
            if frame.generation != self.last_uploaded_gen {
                self.clear(render_state);
                self.last_uploaded_gen = frame.generation;
            }
            return None;
        }

        if frame.generation == self.last_uploaded_gen
            && let Some(tex) = self.current_texture()
        {
            return Some(tex);
        }

        if frame.width > self.max_texture_dim
            || frame.height > self.max_texture_dim
            || !frame.has_valid_data()
        {
            return self.current_texture();
        }

        let upload_mode = UploadMode::from_format(frame.layout.format, self.supports_16bit_norm);
        match upload_mode {
            None => {
                if frame.plane_slice(0).is_none() {
                    return self.current_texture();
                }
            }
            Some(mode) => {
                if !validate_yuv_planes(frame, mode) {
                    return self.current_texture();
                }
            }
        }

        let target_changed = self
            .output_target
            .as_ref()
            .is_none_or(|cur| cur.spec.width != frame.width || cur.spec.height != frame.height);
        let (target, _) = ReusableTexture::ensure(
            &mut self.output_target,
            &render_state.device,
            "frameline_video_rgba8_output",
            PlaneTextureSpec {
                width: frame.width,
                height: frame.height,
                format: wgpu::TextureFormat::Rgba8Unorm,
            },
            wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
        );

        let mut renderer_guard = render_state.renderer.write();
        match (self.registered_id, target_changed) {
            (None, _) => {
                let id = renderer_guard.register_native_texture(
                    &render_state.device,
                    &target.view,
                    wgpu::FilterMode::Linear,
                );
                self.registered_id = Some(id);
            }
            (Some(id), true) => {
                renderer_guard.update_egui_texture_from_wgpu_texture(
                    &render_state.device,
                    &target.view,
                    wgpu::FilterMode::Linear,
                    id,
                );
            }
            (Some(_), false) => {}
        }
        drop(renderer_guard);

        match upload_mode {
            None => {
                let Some(rgba_bytes) = frame.plane_slice(0) else {
                    return self.current_texture();
                };
                render_state.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &target.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    rgba_bytes,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(frame.layout.plane_strides[0]),
                        rows_per_image: Some(frame.height),
                    },
                    wgpu::Extent3d {
                        width: frame.width,
                        height: frame.height,
                        depth_or_array_layers: 1,
                    },
                );
            }
            Some(mode) => {
                if !self.upload_yuv_and_render(render_state, frame, mode) {
                    return self.current_texture();
                }
            }
        }

        self.last_uploaded_gen = frame.generation;
        self.last_size = (frame.width, frame.height);
        self.current_texture()
    }

    fn upload_yuv_and_render(
        &mut self,
        render_state: &RenderState,
        frame: &DecodedFrame,
        mode: UploadMode,
    ) -> bool {
        let Some((yw, yh, _)) = frame.layout.plane_dimensions(frame.width, frame.height, 0) else {
            return false;
        };
        let Some(y_bytes) = frame.plane_slice(0) else {
            return false;
        };
        let Some((uw, uh, _)) = frame.layout.plane_dimensions(frame.width, frame.height, 1) else {
            return false;
        };
        let Some(u_bytes) = frame.plane_slice(1) else {
            return false;
        };
        let v_plane = if mode == UploadMode::Yuv420p {
            let Some((vw, vh, _)) = frame.layout.plane_dimensions(frame.width, frame.height, 2)
            else {
                return false;
            };
            let Some(v_bytes) = frame.plane_slice(2) else {
                return false;
            };
            Some((vw, vh, v_bytes))
        } else {
            None
        };

        let device = &render_state.device;
        let queue = &render_state.queue;

        let uniforms = build_uniform_bytes(
            frame.width,
            frame.height,
            frame.layout.color_space,
            frame.layout.color_range,
            mode,
        );
        queue.write_buffer(&self.uniform_buffer, 0, &uniforms);

        let (y_fmt, uv_fmt) = match mode {
            UploadMode::Nv12 | UploadMode::Yuv420p => {
                (wgpu::TextureFormat::R8Unorm, wgpu::TextureFormat::Rg8Unorm)
            }
            UploadMode::P010Unorm => (
                wgpu::TextureFormat::R16Unorm,
                wgpu::TextureFormat::Rg16Unorm,
            ),
            UploadMode::P010Uint => (wgpu::TextureFormat::R16Uint, wgpu::TextureFormat::Rg16Uint),
        };

        let mut plane_recreated = false;

        let (y_tex, y_rec) = ReusableTexture::ensure(
            &mut self.plane_y,
            device,
            "frameline_yuv_y",
            PlaneTextureSpec {
                width: yw,
                height: yh,
                format: y_fmt,
            },
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        plane_recreated |= y_rec;
        upload_plane(
            queue,
            &y_tex.texture,
            y_bytes,
            frame.layout.plane_strides[0],
            yw,
            yh,
        );

        let u_plane_fmt = if mode == UploadMode::Yuv420p {
            wgpu::TextureFormat::R8Unorm
        } else {
            uv_fmt
        };
        let (u_tex, u_rec) = ReusableTexture::ensure(
            &mut self.plane_u,
            device,
            "frameline_yuv_u_or_uv",
            PlaneTextureSpec {
                width: uw,
                height: uh,
                format: u_plane_fmt,
            },
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        plane_recreated |= u_rec;
        upload_plane(
            queue,
            &u_tex.texture,
            u_bytes,
            frame.layout.plane_strides[1],
            uw,
            uh,
        );

        if let Some((vw, vh, v_bytes)) = v_plane {
            let (v_tex, v_rec) = ReusableTexture::ensure(
                &mut self.plane_v,
                device,
                "frameline_yuv_v",
                PlaneTextureSpec {
                    width: vw,
                    height: vh,
                    format: wgpu::TextureFormat::R8Unorm,
                },
                wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            );
            plane_recreated |= v_rec;
            upload_plane(
                queue,
                &v_tex.texture,
                v_bytes,
                frame.layout.plane_strides[2],
                vw,
                vh,
            );
        }

        if plane_recreated {
            self.plane_version = self.plane_version.wrapping_add(1);
            self.cached_bind_group = None;
        }

        let reuse_bg = self
            .cached_bind_group
            .as_ref()
            .is_some_and(|(m, ver, _)| *m == mode && *ver == self.plane_version);
        if !reuse_bg {
            let y_view = &self.plane_y.as_ref().expect("plane_y uploaded").view;
            let u_view = &self.plane_u.as_ref().expect("plane_u uploaded").view;
            let v_view = self
                .plane_v
                .as_ref()
                .filter(|_| mode == UploadMode::Yuv420p)
                .map_or(&self.dummy_r8_view, |t| &t.view);

            let bind_group = match mode {
                UploadMode::P010Uint => device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("frameline_p010_uint_bg"),
                    layout: &self.p010_uint_bind_group_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(y_view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(u_view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: self.uniform_buffer.as_entire_binding(),
                        },
                    ],
                }),
                UploadMode::Nv12 | UploadMode::Yuv420p | UploadMode::P010Unorm => device
                    .create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("frameline_yuv_unorm_bg"),
                        layout: &self.unorm_bind_group_layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::TextureView(y_view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::TextureView(u_view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: wgpu::BindingResource::TextureView(v_view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 3,
                                resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                            },
                            wgpu::BindGroupEntry {
                                binding: 4,
                                resource: self.uniform_buffer.as_entire_binding(),
                            },
                        ],
                    }),
            };
            self.cached_bind_group = Some((mode, self.plane_version, bind_group));
        }

        self.ensure_pipeline(device, mode);
        let Some(target) = &self.output_target else {
            return false;
        };
        let Some((_, _, bind_group)) = &self.cached_bind_group else {
            return false;
        };
        let pipeline = match mode {
            UploadMode::Nv12 | UploadMode::P010Unorm => {
                self.pipeline_nv12.as_ref().expect("nv12 pipeline built")
            }
            UploadMode::Yuv420p => self
                .pipeline_yuv420p
                .as_ref()
                .expect("yuv420p pipeline built"),
            UploadMode::P010Uint => self
                .pipeline_p010_uint
                .as_ref()
                .expect("p010 uint pipeline built"),
        };

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("frameline_yuv_to_rgb_encoder"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("frameline_yuv_to_rgb_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::DontCare(unsafe {
                            // SAFETY: Fullscreen triangle overwrites every pixel of the target;
                            // `LoadOp::DontCare` still safely satisfies wgpu's enum variant.
                            wgpu::LoadOpDontCare::enabled()
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        queue.submit(std::iter::once(encoder.finish()));
        true
    }

    fn ensure_pipeline(&mut self, device: &wgpu::Device, mode: UploadMode) {
        match mode {
            UploadMode::Nv12 | UploadMode::P010Unorm if self.pipeline_nv12.is_none() => {
                let shader = self.unorm_shader.get_or_insert_with(|| {
                    device.create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("frameline_yuv_unorm_wgsl"),
                        source: wgpu::ShaderSource::Wgsl(YUV_TO_RGB_WGSL.into()),
                    })
                });
                self.pipeline_nv12 = Some(create_yuv_pipeline(
                    device,
                    &self.unorm_pipeline_layout,
                    shader,
                    "fs_nv12",
                    "frameline_nv12_pipeline",
                ));
            }
            UploadMode::Yuv420p if self.pipeline_yuv420p.is_none() => {
                let shader = self.unorm_shader.get_or_insert_with(|| {
                    device.create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("frameline_yuv_unorm_wgsl"),
                        source: wgpu::ShaderSource::Wgsl(YUV_TO_RGB_WGSL.into()),
                    })
                });
                self.pipeline_yuv420p = Some(create_yuv_pipeline(
                    device,
                    &self.unorm_pipeline_layout,
                    shader,
                    "fs_yuv420p",
                    "frameline_yuv420p_pipeline",
                ));
            }
            UploadMode::P010Uint if self.pipeline_p010_uint.is_none() => {
                let shader = self.p010_uint_shader.get_or_insert_with(|| {
                    device.create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("frameline_p010_uint_wgsl"),
                        source: wgpu::ShaderSource::Wgsl(P010_UINT_WGSL.into()),
                    })
                });
                self.pipeline_p010_uint = Some(create_yuv_pipeline(
                    device,
                    &self.p010_uint_pipeline_layout,
                    shader,
                    "fs_p010_uint",
                    "frameline_p010_uint_pipeline",
                ));
            }
            _ => {}
        }
    }
}

fn validate_yuv_planes(frame: &DecodedFrame, mode: UploadMode) -> bool {
    if frame
        .layout
        .plane_dimensions(frame.width, frame.height, 0)
        .is_none()
        || frame.plane_slice(0).is_none()
        || frame
            .layout
            .plane_dimensions(frame.width, frame.height, 1)
            .is_none()
        || frame.plane_slice(1).is_none()
    {
        return false;
    }
    if mode == UploadMode::Yuv420p
        && (frame
            .layout
            .plane_dimensions(frame.width, frame.height, 2)
            .is_none()
            || frame.plane_slice(2).is_none())
    {
        return false;
    }
    true
}

fn bgl_texture_entry(
    binding: u32,
    sample_type: wgpu::TextureSampleType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn bgl_uniform_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: NonZeroU64::new(48),
        },
        count: None,
    }
}

fn create_yuv_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    fs_entry: &str,
    label: &str,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fs_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: wgpu::TextureFormat::Rgba8Unorm,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn upload_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    bytes: &[u8],
    stride: u32,
    width: u32,
    height: u32,
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(stride),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

fn compute_uniform_floats(
    width: u32,
    height: u32,
    color_space: VideoColorSpace,
    color_range: VideoColorRange,
    mode: UploadMode,
) -> [f32; 12] {
    let (y_scale, y_offset, c_scale, c_offset) = match (mode, color_range) {
        (UploadMode::Nv12 | UploadMode::Yuv420p, VideoColorRange::Limited) => (
            255.0_f32 / 219.0,
            -16.0_f32 / 219.0,
            255.0_f32 / 224.0,
            -128.0_f32 / 224.0,
        ),
        (UploadMode::Nv12 | UploadMode::Yuv420p, VideoColorRange::Full) => {
            (1.0_f32, 0.0_f32, 1.0_f32, -128.0_f32 / 255.0)
        }
        (UploadMode::P010Unorm, VideoColorRange::Limited) => {
            let p010_to_code10 = 65535.0_f32 / 64.0;
            (
                p010_to_code10 / 876.0,
                -64.0_f32 / 876.0,
                p010_to_code10 / 896.0,
                -512.0_f32 / 896.0,
            )
        }
        (UploadMode::P010Unorm, VideoColorRange::Full) => {
            let p010_to_code10 = 65535.0_f32 / 64.0;
            (
                p010_to_code10 / 1023.0,
                0.0_f32,
                p010_to_code10 / 1023.0,
                -512.0_f32 / 1023.0,
            )
        }
        (UploadMode::P010Uint, VideoColorRange::Limited) => (
            1.0_f32 / 876.0,
            -64.0_f32 / 876.0,
            1.0_f32 / 896.0,
            -512.0_f32 / 896.0,
        ),
        (UploadMode::P010Uint, VideoColorRange::Full) => (
            1.0_f32 / 1023.0,
            0.0_f32,
            1.0_f32 / 1023.0,
            -512.0_f32 / 1023.0,
        ),
    };

    let (r_cr, g_cb, g_cr, b_cb) = match color_space {
        VideoColorSpace::Bt601 => (1.402_f32, 0.344_136, 0.714_136, 1.772),
        VideoColorSpace::Bt709 => (1.574_8_f32, 0.187_324, 0.468_124, 1.855_6),
        VideoColorSpace::Bt2020 => (1.474_6_f32, 0.164_553, 0.571_353, 1.881_4),
    };

    let chroma_w = width.div_ceil(2) as f32;
    let chroma_h = height.div_ceil(2) as f32;

    [
        y_scale,
        y_offset,
        c_scale,
        c_offset,
        r_cr,
        g_cb,
        g_cr,
        b_cb,
        width as f32,
        height as f32,
        chroma_w,
        chroma_h,
    ]
}

fn build_uniform_bytes(
    width: u32,
    height: u32,
    color_space: VideoColorSpace,
    color_range: VideoColorRange,
    mode: UploadMode,
) -> [u8; 48] {
    let floats = compute_uniform_floats(width, height, color_space, color_range, mode);
    let mut bytes = [0_u8; 48];
    for (idx, val) in floats.into_iter().enumerate() {
        bytes[idx * 4..idx * 4 + 4].copy_from_slice(&val.to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use video_player_media::VideoFrameLayout;
    use video_player_sync::TimelineEpoch;

    fn eval_cpu_uniform_math(floats: [f32; 12], y_raw: f32, u_raw: f32, v_raw: f32) -> [f32; 3] {
        let y = y_raw * floats[0] + floats[1];
        let cb = u_raw * floats[2] + floats[3];
        let cr = v_raw * floats[2] + floats[3];
        let r = (y + floats[4] * cr).clamp(0.0, 1.0);
        let g = (y - floats[5] * cb - floats[6] * cr).clamp(0.0, 1.0);
        let b = (y + floats[7] * cb).clamp(0.0, 1.0);
        [r, g, b]
    }

    #[test]
    fn uniform_math_maps_bt601_bt709_bt2020_and_p010_accurately() {
        // 8-bit limited black (16, 128, 128) & white (235, 128, 128)
        for spc in [
            VideoColorSpace::Bt601,
            VideoColorSpace::Bt709,
            VideoColorSpace::Bt2020,
        ] {
            let f = compute_uniform_floats(16, 16, spc, VideoColorRange::Limited, UploadMode::Nv12);
            let blk = eval_cpu_uniform_math(f, 16.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0);
            let wht = eval_cpu_uniform_math(f, 235.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0);
            assert!(blk.iter().all(|&c| c.abs() < 1e-4), "{spc:?} black={blk:?}");
            assert!(
                wht.iter().all(|&c| (c - 1.0).abs() < 1e-4),
                "{spc:?} white={wht:?}"
            );
        }

        // P010 Unorm & Uint limited white (code10 = 940, 512, 512)
        let f_unorm = compute_uniform_floats(
            16,
            16,
            VideoColorSpace::Bt709,
            VideoColorRange::Limited,
            UploadMode::P010Unorm,
        );
        let wht_unorm = eval_cpu_uniform_math(
            f_unorm,
            (940_u32 * 64) as f32 / 65535.0,
            (512_u32 * 64) as f32 / 65535.0,
            (512_u32 * 64) as f32 / 65535.0,
        );
        assert!(wht_unorm.iter().all(|&c| (c - 1.0).abs() < 1e-4));

        let f_uint = compute_uniform_floats(
            16,
            16,
            VideoColorSpace::Bt709,
            VideoColorRange::Full,
            UploadMode::P010Uint,
        );
        let wht_uint = eval_cpu_uniform_math(f_uint, 1023.0, 512.0, 512.0);
        assert!(wht_uint.iter().all(|&c| (c - 1.0).abs() < 1e-4));
    }

    #[test]
    fn gpu_yuv_presenter_converts_nv12_yuv420p_p010_and_rgba8_without_leaks() {
        let Some(existing) = crate::get_or_init_shared_wgpu() else {
            // Skip gracefully on headless environments with no DX12/GPU adapter.
            return;
        };

        let target_format = wgpu::TextureFormat::Bgra8UnormSrgb;
        let egui_renderer = egui_wgpu::Renderer::new(
            &existing.device,
            target_format,
            egui_wgpu::RendererOptions {
                msaa_samples: 1,
                depth_stencil_format: None,
                dithering: false,
                ..Default::default()
            },
        );
        let render_state = RenderState {
            adapter: existing.adapter,
            available_adapters: Vec::new(),
            instance: existing.instance,
            device: existing.device,
            queue: existing.queue,
            target_format,
            renderer: std::sync::Arc::new(egui::mutex::RwLock::new(egui_renderer)),
        };

        let mut presenter = GpuVideoPresenter::new(&render_state);

        // 1. Render odd-dimension 5x3 NV12 limited pure-green-ish or white frame: (235, 128, 128) -> (255,255,255)
        let mut nv12_data = vec![235_u8; 5 * 3];
        nv12_data.extend(std::iter::repeat_n(128_u8, 3 * 2 * 2));
        let nv12_frame = DecodedFrame {
            width: 5,
            height: 3,
            pts_sec: 0.0,
            epoch: TimelineEpoch::INITIAL,
            generation: 1,
            layout: VideoFrameLayout::nv12(5, 3, VideoColorSpace::Bt709, VideoColorRange::Limited),
            data: nv12_data,
        };
        let (tex_id, dims) = presenter
            .present_frame(&render_state, &nv12_frame)
            .expect("nv12 present");
        assert_eq!(dims, (5, 3));
        assert!(render_state.renderer.read().texture(&tex_id).is_some());

        let px_nv12 =
            readback_first_pixel(&render_state, presenter.output_target.as_ref().unwrap());
        assert!(
            px_nv12[0] >= 250 && px_nv12[1] >= 250 && px_nv12[2] >= 250 && px_nv12[3] == 255,
            "unexpected NV12 white pixel: {px_nv12:?}"
        );

        // Same-dimension second NV12 frame reuses plane textures and cached bind group.
        let plane_ver_before = presenter.plane_version;
        let bg_ver_before = presenter
            .cached_bind_group
            .as_ref()
            .expect("cached bind group created")
            .1;
        assert_eq!(bg_ver_before, plane_ver_before);

        let mut nv12_same_size = nv12_frame.clone();
        nv12_same_size.generation = 2;
        presenter
            .present_frame(&render_state, &nv12_same_size)
            .expect("second same-size nv12 present");
        assert_eq!(presenter.plane_version, plane_ver_before);
        assert_eq!(
            presenter
                .cached_bind_group
                .as_ref()
                .expect("cached bind group kept")
                .1,
            plane_ver_before
        );

        // Truncated/invalid YUV frame must not register garbage or overwrite last_uploaded_gen.
        let mut corrupt_nv12 = DecodedFrame {
            width: 8,
            height: 8,
            pts_sec: 0.05,
            epoch: TimelineEpoch::INITIAL,
            generation: 99,
            layout: VideoFrameLayout::nv12(8, 8, VideoColorSpace::Bt709, VideoColorRange::Limited),
            data: vec![0_u8; 16],
        };
        corrupt_nv12.layout.plane_offsets[1] = 9999;
        let kept = presenter.present_frame(&render_state, &corrupt_nv12);
        assert_eq!(kept, Some((tex_id, (5, 3))));
        assert_eq!(presenter.last_uploaded_gen, 2);

        // 2. Render 4x4 YUV420P full-range black frame: (0, 128, 128) -> (0,0,0)
        let mut yuv420_data = vec![0_u8; 4 * 4];
        yuv420_data.extend(std::iter::repeat_n(128_u8, 2 * 2 * 2));
        let yuv420_frame = DecodedFrame {
            width: 4,
            height: 4,
            pts_sec: 0.1,
            epoch: TimelineEpoch::INITIAL,
            generation: 3,
            layout: VideoFrameLayout::yuv420p(4, 4, VideoColorSpace::Bt601, VideoColorRange::Full),
            data: yuv420_data,
        };
        let (tex_id_2, dims_2) = presenter
            .present_frame(&render_state, &yuv420_frame)
            .expect("yuv420p present");
        assert_eq!(
            tex_id_2, tex_id,
            "native TextureId must be reused across resizes"
        );
        assert_eq!(dims_2, (4, 4));
        let px_yuv420 =
            readback_first_pixel(&render_state, presenter.output_target.as_ref().unwrap());
        assert!(
            px_yuv420[0] <= 2 && px_yuv420[1] <= 2 && px_yuv420[2] <= 2 && px_yuv420[3] == 255,
            "unexpected YUV420P black pixel: {px_yuv420:?}"
        );

        // 3. Render 4x4 P010 limited white: Y = 940<<6, UV = 512<<6 -> (255,255,255)
        let mut p010_data = Vec::with_capacity(4 * 4 * 2 + 2 * 2 * 4);
        let y16 = (940_u16 << 6).to_le_bytes();
        let uv16 = (512_u16 << 6).to_le_bytes();
        for _ in 0..(4 * 4) {
            p010_data.extend_from_slice(&y16);
        }
        for _ in 0..(2 * 2 * 2) {
            p010_data.extend_from_slice(&uv16);
        }
        let p010_frame = DecodedFrame {
            width: 4,
            height: 4,
            pts_sec: 0.2,
            epoch: TimelineEpoch::INITIAL,
            generation: 4,
            layout: VideoFrameLayout::p010(4, 4, VideoColorSpace::Bt2020, VideoColorRange::Limited),
            data: p010_data,
        };
        presenter
            .present_frame(&render_state, &p010_frame)
            .expect("p010 present");
        let px_p010 =
            readback_first_pixel(&render_state, presenter.output_target.as_ref().unwrap());
        assert!(
            px_p010[0] >= 250 && px_p010[1] >= 250 && px_p010[2] >= 250 && px_p010[3] == 255,
            "unexpected P010 white pixel: {px_p010:?}"
        );

        // 4. Render 2x2 RGBA8 fallback frame cleanly into same TextureId
        let rgba_frame = DecodedFrame {
            width: 2,
            height: 2,
            pts_sec: 0.3,
            epoch: TimelineEpoch::INITIAL,
            generation: 5,
            layout: VideoFrameLayout::rgba8(2),
            data: [12_u8, 34, 56, 255].repeat(4),
        };
        presenter
            .present_frame(&render_state, &rgba_frame)
            .expect("rgba8 fallback present");
        let px_rgba =
            readback_first_pixel(&render_state, presenter.output_target.as_ref().unwrap());
        assert_eq!(px_rgba, [12, 34, 56, 255]);

        // 5. Clear frees the native egui TextureId cleanly.
        presenter.clear(&render_state);
        assert!(render_state.renderer.read().texture(&tex_id).is_none());
        assert!(presenter.cached_bind_group.is_none());
    }

    fn readback_first_pixel(render_state: &RenderState, target: &ReusableTexture) -> [u8; 4] {
        let staging = render_state.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("frameline_test_readback"),
            size: 256,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder =
            render_state
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("frameline_test_readback_enc"),
                });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: Some(1),
                },
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        render_state.queue.submit(std::iter::once(encoder.finish()));

        let slice = staging.slice(0..4);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = render_state.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        });
        rx.recv().unwrap().unwrap();
        let data = slice.get_mapped_range().expect("mapped staging view");
        let px = [data[0], data[1], data[2], data[3]];
        drop(data);
        staging.unmap();
        px
    }
}
