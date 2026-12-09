//! GPU setup and drawing: the video picture (YUV → RGB in a shader) and egui on top.

use anyhow::{Context, Result};
use beam_client::DecodedFrame;
use egui_wgpu::wgpu;
use egui_winit::winit::window::Window;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Gfx {
    pub window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    modes: Vec<wgpu::PresentMode>,
    pub egui: egui_wgpu::Renderer,
    video: VideoRenderer,
    /// How long the last frame waited for the screen to free a buffer.
    pub last_acquire: Duration,
}

impl Gfx {
    pub fn new(window: Arc<Window>, low_latency: bool) -> Result<Self> {
        // On Windows prefer Direct3D 12 (robust against third-party Vulkan overlay
        // layers), falling back to everything else wgpu supports, OpenGL included.
        let attempts: &[wgpu::Backends] = if cfg!(windows) {
            &[wgpu::Backends::DX12, wgpu::Backends::all()]
        } else {
            &[wgpu::Backends::all()]
        };
        let mut found = None;
        for &backends in attempts {
            let mut desc = wgpu::InstanceDescriptor::from_env_or_default();
            if std::env::var_os("WGPU_BACKEND").is_none() {
                desc.backends = backends;
            }
            if std::env::var_os("BEAM_GPU_DEBUG").is_none() {
                desc.flags = wgpu::InstanceFlags::empty();
            }
            let instance = wgpu::Instance::new(&desc);
            let Ok(surface) = instance.create_surface(window.clone()) else { continue };
            let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::None,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
            }));
            if let Ok(adapter) = adapter {
                found = Some((surface, adapter));
                break;
            }
        }
        let (surface, adapter) = found.context("no compatible graphics adapter")?;
        log::info!("graphics: {:?}", adapter.get_info());
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("beam"),
            required_limits: wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits()),
            ..Default::default()
        }))
        .context("creating graphics device")?;

        let caps = surface.get_capabilities(&adapter);
        // egui and our shader both output gamma-encoded colour, so use a non-sRGB target.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 1,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
        };
        let egui = egui_wgpu::Renderer::new(&device, format, egui_wgpu::RendererOptions::default());
        let video = VideoRenderer::new(&device, format);
        let mut gfx = Gfx { window, surface, device, queue, config, modes: caps.present_modes, egui, video, last_acquire: Duration::ZERO };
        gfx.set_low_latency(low_latency);
        Ok(gfx)
    }

    /// Picks how frames reach the screen. Drawing must never wait for vsync:
    /// the window's thread also delivers mouse input, and a blocked thread
    /// makes mouse movement arrive in bursts (hitches on the host).
    ///
    /// * Windows: mailbox (no tearing, no waiting); "lowest latency" uses immediate.
    /// * macOS: Metal has no mailbox; immediate turns display sync off, and since
    ///   the window server composites windows, that doesn't tear.
    /// * Fifo (wait for vsync) only as a last resort, with an extra buffer.
    pub fn set_low_latency(&mut self, low_latency: bool) {
        use wgpu::PresentMode::*;
        let order: &[wgpu::PresentMode] = if low_latency || cfg!(target_os = "macos") {
            &[Immediate, Mailbox, Fifo]
        } else {
            &[Mailbox, Immediate, Fifo]
        };
        let mode = order.iter().copied().find(|m| self.modes.contains(m)).unwrap_or(Fifo);
        if mode != self.config.present_mode {
            log::info!("present mode {mode:?}");
        }
        self.config.present_mode = mode;
        self.config.desired_maximum_frame_latency = if mode == Fifo { 2 } else { 1 };
        self.surface.configure(&self.device, &self.config);
    }

    pub fn max_texture_side(&self) -> usize {
        self.device.limits().max_texture_dimension_2d as usize
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.config.width = width;
            self.config.height = height;
            self.surface.configure(&self.device, &self.config);
        }
    }

    pub fn upload_video(&mut self, frame: &DecodedFrame) {
        self.video.upload(&self.device, &self.queue, frame);
    }

    pub fn clear_video(&mut self) {
        self.video.planes = None;
    }

    pub fn video_size(&self) -> Option<(u32, u32)> {
        self.video.planes.as_ref().map(|p| p.size)
    }

    pub fn render(
        &mut self,
        jobs: &[egui::ClippedPrimitive],
        textures: &egui::TexturesDelta,
        pixels_per_point: f32,
        show_video: bool,
    ) {
        let acquire = Instant::now();
        let frame = self.surface.get_current_texture();
        self.last_acquire = acquire.elapsed();
        let frame = match frame {
            Ok(f) => f,
            Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Lost) => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
            Err(e) => {
                log::warn!("no frame to draw into after {:.0} ms: {e}", self.last_acquire.as_secs_f64() * 1000.0);
                return;
            }
        };
        let view = frame.texture.create_view(&Default::default());
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.config.width, self.config.height],
            pixels_per_point,
        };
        for (id, delta) in &textures.set {
            self.egui.update_texture(&self.device, &self.queue, *id, delta);
        }
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let extra = self.egui.update_buffers(&self.device, &self.queue, &mut encoder, jobs, &screen);
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("beam"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                })
                .forget_lifetime();
            if show_video {
                self.video.draw(&mut pass, self.config.width, self.config.height);
            }
            pass.set_viewport(0.0, 0.0, self.config.width as f32, self.config.height as f32, 0.0, 1.0);
            self.egui.render(&mut pass, jobs, &screen);
        }
        self.queue.submit(extra.into_iter().chain([encoder.finish()]));
        self.window.pre_present_notify();
        frame.present();
        for id in &textures.free {
            self.egui.free_texture(id);
        }
    }
}

struct Planes {
    size: (u32, u32),
    y: wgpu::Texture,
    u: wgpu::Texture,
    v: wgpu::Texture,
    bind: wgpu::BindGroup,
}

struct VideoRenderer {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    planes: Option<Planes>,
}

const SHADER: &str = r#"
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VsOut {
    var p = array<vec2<f32>, 4>(vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(-1.0, 1.0), vec2(1.0, 1.0));
    var t = array<vec2<f32>, 4>(vec2(0.0, 1.0), vec2(1.0, 1.0), vec2(0.0, 0.0), vec2(1.0, 0.0));
    var o: VsOut;
    o.pos = vec4(p[i], 0.0, 1.0);
    o.uv = t[i];
    return o;
}

@group(0) @binding(0) var tex_y: texture_2d<f32>;
@group(0) @binding(1) var tex_u: texture_2d<f32>;
@group(0) @binding(2) var tex_v: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;

// BT.709, limited range — matches the host's encoder.
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let y = (textureSample(tex_y, samp, in.uv).r - 16.0 / 255.0) * (255.0 / 219.0);
    let u = (textureSample(tex_u, samp, in.uv).r - 128.0 / 255.0) * (255.0 / 224.0);
    let v = (textureSample(tex_v, samp, in.uv).r - 128.0 / 255.0) * (255.0 / 224.0);
    let rgb = vec3(y + 1.5748 * v, y - 0.1873 * u - 0.4681 * v, y + 1.8556 * u);
    return vec4(clamp(rgb, vec3(0.0), vec3(1.0)), 1.0);
}
"#;

impl VideoRenderer {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("video"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("video"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
                tex_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("video"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("video"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("video"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        VideoRenderer { pipeline, layout, sampler, planes: None }
    }

    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, f: &DecodedFrame) {
        let size = (f.width, f.height);
        let (cw, ch) = (f.width.div_ceil(2), f.height.div_ceil(2));
        if self.planes.as_ref().is_none_or(|p| p.size != size) {
            let make = |w: u32, h: u32, label: &str| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::R8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                })
            };
            let (y, u, v) = (make(f.width, f.height, "y"), make(cw, ch, "u"), make(cw, ch, "v"));
            let views = [&y, &u, &v].map(|t| t.create_view(&Default::default()));
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("video"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&views[0]) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&views[1]) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&views[2]) },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                ],
            });
            self.planes = Some(Planes { size, y, u, v, bind });
        }
        let p = self.planes.as_ref().unwrap();
        let write = |tex: &wgpu::Texture, data: &[u8], w: u32, h: u32| {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                data,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w), rows_per_image: Some(h) },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
        };
        write(&p.y, &f.y, f.width, f.height);
        write(&p.u, &f.u, cw, ch);
        write(&p.v, &f.v, cw, ch);
    }

    /// Draws the picture letterboxed to keep its aspect ratio.
    fn draw(&self, pass: &mut wgpu::RenderPass<'static>, target_w: u32, target_h: u32) {
        let Some(p) = &self.planes else { return };
        let (vw, vh) = (p.size.0 as f32, p.size.1 as f32);
        let (tw, th) = (target_w as f32, target_h as f32);
        let scale = (tw / vw).min(th / vh);
        let (w, h) = ((vw * scale).round(), (vh * scale).round());
        let (x, y) = (((tw - w) / 2.0).floor(), ((th - h) / 2.0).floor());
        pass.set_viewport(x, y, w.max(1.0), h.max(1.0), 0.0, 1.0);
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &p.bind, &[]);
        pass.draw(0..4, 0..1);
    }
}
