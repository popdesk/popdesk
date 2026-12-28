//! Decodes video and puts it on the screen, skipping every queue it can.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;

use anyhow::{Context as _, Result};

use crate::area::fit;
use crate::h264::Gaps;
use crate::on_unix::video::decoder::{Decoder, Plane};

pub enum ToRender {
    Video {
        data: Arc<[u8]>,
        intact: bool,
    },
    /// The window has this size now.
    Size(u32, u32),
    /// The window was uncovered.
    Redraw,
    Close,
}

/// Runs until the window closes. `picture_size` tells the window how to map the mouse.
pub fn run(
    instance: &wgpu::Instance,
    surface: wgpu::Surface<'static>,
    size: (u32, u32),
    inbox: &Receiver<ToRender>,
    picture_size: &AtomicU64,
    ask_for_keyframe: &dyn Fn(),
) -> Result<()> {
    let mut decoder = Decoder::new()?;
    let mut screen = pollster::block_on(Screen::new(instance, surface, size))?;
    let mut gaps = Gaps::default();
    // Some desktops only show a window once there's something in it.
    screen.show()?;

    loop {
        let Ok(first) = inbox.recv() else {
            return Ok(());
        };
        let mut next = Some(first);
        // Decode everything that has arrived, but only show the newest.
        while let Some(message) = next {
            next = inbox.try_recv().ok();
            match message {
                ToRender::Close => return Ok(()),
                ToRender::Redraw => {}
                ToRender::Size(width, height) => screen.resize((width, height)),
                ToRender::Video { data, intact } => {
                    if !gaps.may_decode(&data, intact, ask_for_keyframe) {
                        continue;
                    }
                    let is_newest = !matches!(next, Some(ToRender::Video { .. }));
                    let decoded = decoder.decode(&data, |planes| {
                        let (width, height) = planes[0].size;
                        let size = u64::from(width) << 32 | u64::from(height);
                        picture_size.store(size, Ordering::Relaxed);
                        if is_newest {
                            screen.upload(planes);
                        }
                    });
                    if !decoded {
                        gaps.failed(ask_for_keyframe);
                    }
                }
            }
        }
        screen.show()?;
    }
}

const SHADERS: &str = "
struct Corner {
    @builtin(position) position: vec4f,
    @location(0) at: vec2f,
}

// One triangle that covers the whole picture, so there's no seam down the middle.
@vertex
fn corner(@builtin(vertex_index) id: u32) -> Corner {
    var c: Corner;
    c.at = vec2f(f32((id << 1u) & 2u), f32(id & 2u));
    c.position = vec4f(c.at * vec2f(2., -2.) + vec2f(-1., 1.), 0., 1.);
    return c;
}

@group(0) @binding(0) var brightness: texture_2d<f32>;
@group(0) @binding(1) var blueness: texture_2d<f32>;
@group(0) @binding(2) var redness: texture_2d<f32>;
@group(0) @binding(3) var smoothing: sampler;

// BT.709 with limited range.
@fragment
fn pixel(c: Corner) -> @location(0) vec4f {
    let y = 1.164384 * (textureSample(brightness, smoothing, c.at).r - 16. / 255.);
    let u = textureSample(blueness, smoothing, c.at).r - 128. / 255.;
    let v = textureSample(redness, smoothing, c.at).r - 128. / 255.;
    let colour = vec3f(y + 1.792741 * v, y - 0.213249 * u - 0.532909 * v, y + 2.112402 * u);
    return vec4f(clamp(colour, vec3f(0.), vec3f(1.)), 1.);
}
";

struct Screen {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    smoothing: wgpu::Sampler,
    picture: Option<Textures>,
}

struct Textures {
    size: (u32, u32),
    planes: [wgpu::Texture; 3],
    group: wgpu::BindGroup,
}

impl Screen {
    async fn new(
        instance: &wgpu::Instance,
        surface: wgpu::Surface<'static>,
        size: (u32, u32),
    ) -> Result<Self> {
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                compatible_surface: Some(&surface),
                ..Default::default()
            })
            .await
            .context("there's no graphics driver that can show the picture")?;
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                required_limits: wgpu::Limits::downlevel_webgl2_defaults()
                    .using_resolution(adapter.limits()),
                ..Default::default()
            })
            .await
            .context("the graphics driver doesn't work")?;
        let mut config = surface
            .get_default_config(&adapter, size.0.max(1), size.1.max(1))
            .context("the graphics driver can't draw in this window")?;
        // The picture's colours are ready for the screen, so nothing may change them.
        config.format = config.format.remove_srgb_suffix();
        let offered = surface.get_capabilities(&adapter).formats;
        if !offered.contains(&config.format)
            && let Some(plain) = offered
                .iter()
                .find(|format| **format == format.remove_srgb_suffix())
        {
            config.format = *plain;
        }
        // Shows a frame at once instead of waiting for the next refresh.
        config.present_mode = wgpu::PresentMode::AutoNoVsync;
        config.desired_maximum_frame_latency = 1;
        surface.configure(&device, &config);

        let shaders = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(SHADERS.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: None,
            vertex: wgpu::VertexState {
                module: &shaders,
                entry_point: Some("corner"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shaders,
                entry_point: Some("pixel"),
                targets: &[Some(config.format.into())],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let smoothing = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Ok(Self {
            surface,
            config,
            device,
            queue,
            pipeline,
            smoothing,
            picture: None,
        })
    }

    fn resize(&mut self, (width, height): (u32, u32)) {
        let largest = self.device.limits().max_texture_dimension_2d;
        // A minimised window has no size, but the graphics driver needs one.
        self.config.width = width.clamp(1, largest);
        self.config.height = height.clamp(1, largest);
        self.surface.configure(&self.device, &self.config);
    }

    fn upload(&mut self, planes: [Plane; 3]) {
        let size = planes[0].size;
        let textures = match self.picture.take() {
            Some(textures) if textures.size == size => textures,
            _ => self.create_textures(&planes),
        };
        for (plane, texture) in planes.iter().zip(&textures.planes) {
            self.queue.write_texture(
                texture.as_image_copy(),
                plane.pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(plane.pitch),
                    rows_per_image: None,
                },
                texture.size(),
            );
        }
        self.picture = Some(textures);
    }

    fn create_textures(&self, planes: &[Plane; 3]) -> Textures {
        let create = |plane: &Plane| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: plane.size.0,
                    height: plane.size.1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                texture_binding_view_dimension: None,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let textures = [create(&planes[0]), create(&planes[1]), create(&planes[2])];
        let views = textures
            .each_ref()
            .map(|texture| texture.create_view(&wgpu::TextureViewDescriptor::default()));
        let entry = |binding, resource| wgpu::BindGroupEntry { binding, resource };
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                entry(0, wgpu::BindingResource::TextureView(&views[0])),
                entry(1, wgpu::BindingResource::TextureView(&views[1])),
                entry(2, wgpu::BindingResource::TextureView(&views[2])),
                entry(3, wgpu::BindingResource::Sampler(&self.smoothing)),
            ],
        });
        Textures {
            size: planes[0].size,
            planes: textures,
            group,
        }
    }

    fn show(&mut self) -> Result<()> {
        use wgpu::CurrentSurfaceTexture as Current;
        let mut current = self.surface.get_current_texture();
        if matches!(
            current,
            Current::Suboptimal(_) | Current::Lost | Current::Outdated
        ) {
            drop(current);
            self.surface.configure(&self.device, &self.config);
            current = self.surface.get_current_texture();
        }
        let frame = match current {
            Current::Success(frame) | Current::Suboptimal(frame) => frame,
            Current::Validation => anyhow::bail!("couldn't update the window"),
            // Nobody can see it at the moment.
            _ => return Ok(()),
        };
        let size = (frame.texture.width(), frame.texture.height());
        let target = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut commands = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = commands.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            if let Some(picture) = &self.picture {
                let area = fit(picture.size, size);
                pass.set_viewport(
                    area.x as f32,
                    area.y as f32,
                    area.width as f32,
                    area.height as f32,
                    0.,
                    1.,
                );
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &picture.group, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        self.queue.submit([commands.finish()]);
        self.queue.present(frame);
        Ok(())
    }
}
