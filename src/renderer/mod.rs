//! wgpu-based renderer for procedural content

mod infinite_zoom;
mod offscreen;
mod pipeline;

pub use offscreen::{render_offscreen, OffscreenFrame};
pub use pipeline::*;
// infinite_zoom exports are public API for external consumers.
#[allow(unused_imports)]
pub use infinite_zoom::*;

use crate::app::{RenderMode, ViewerState};
use crate::decoder::Decoder;
use crate::ui::Ui;
use anyhow::Result;
use image::RgbaImage;
use std::sync::Arc;
use wgpu::{
    Backends, BufferDescriptor, BufferUsages, Color, CommandEncoderDescriptor,
    CurrentSurfaceTexture, Device, DeviceDescriptor, Extent3d, Features, Instance,
    InstanceDescriptor, Limits, LoadOp, MapMode, Operations, Origin3d, PowerPreference,
    PresentMode, Queue, RenderPassColorAttachment, RenderPassDescriptor, RequestAdapterOptions,
    StoreOp, Surface, SurfaceConfiguration, TexelCopyBufferInfo, TexelCopyBufferLayout,
    TexelCopyTextureInfo, TextureAspect, TextureDescriptor, TextureDimension, TextureUsages,
    TextureViewDescriptor, COPY_BYTES_PER_ROW_ALIGNMENT,
};
use winit::{dpi::PhysicalSize, event::WindowEvent, window::Window};

/// Main renderer
#[allow(clippy::struct_field_names)]
pub struct Renderer {
    surface: Surface<'static>,
    device: Device,
    queue: Queue,
    config: SurfaceConfiguration,
    size: PhysicalSize<u32>,
    // 2D procedural pipeline
    procedural_pipeline: ProceduralPipeline,
    // 3D SDF raymarching pipeline
    sdf_pipeline: SdfPipeline,
    egui_renderer: egui_wgpu::Renderer,
    egui_state: egui_winit::State,
    egui_ctx: egui::Context,
    start_time: std::time::Instant,
    window: Arc<Window>,
}

/// What [`Renderer::render`] did with one redraw request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOutcome {
    /// A frame was drawn and presented.
    Drawn,
    /// The window is occluded (hidden, minimised, behind a locked screen): nothing was drawn, and asking again
    /// at once returns the same answer, so the caller waits for the window to come back before redrawing.
    Occluded,
    /// Acquiring the surface texture timed out: nothing was drawn, try again on the next frame.
    TimedOut,
}

/// A surface texture to draw into, or why there is none this frame.
enum Acquired {
    Texture(wgpu::SurfaceTexture),
    Occluded,
    TimedOut,
}

/// Acquire the next surface texture: an outdated surface is reconfigured once and asked again; an occluded
/// window or a timeout is reported, not an error; a lost surface or a validation error is an error.
fn acquire(
    surface: &Surface<'static>,
    device: &Device,
    config: &SurfaceConfiguration,
) -> Result<Acquired> {
    let first = surface.get_current_texture();
    let got = if matches!(first, CurrentSurfaceTexture::Outdated) {
        surface.configure(device, config);
        surface.get_current_texture()
    } else {
        first
    };
    match got {
        CurrentSurfaceTexture::Success(t) | CurrentSurfaceTexture::Suboptimal(t) => {
            Ok(Acquired::Texture(t))
        }
        CurrentSurfaceTexture::Occluded => Ok(Acquired::Occluded),
        CurrentSurfaceTexture::Timeout => Ok(Acquired::TimedOut),
        other => Err(anyhow::anyhow!(
            "surface texture: {}",
            surface_state(&other)
        )),
    }
}

fn surface_state(t: &CurrentSurfaceTexture) -> &'static str {
    match t {
        CurrentSurfaceTexture::Success(_) => "success",
        CurrentSurfaceTexture::Suboptimal(_) => "suboptimal",
        CurrentSurfaceTexture::Timeout => "timeout",
        CurrentSurfaceTexture::Occluded => "occluded",
        CurrentSurfaceTexture::Outdated => "outdated",
        CurrentSurfaceTexture::Lost => "lost",
        CurrentSurfaceTexture::Validation => "validation error",
    }
}

impl Renderer {
    /// Create a new renderer for the given window.
    ///
    /// # Errors
    ///
    /// Returns an error if no suitable GPU adapter is found or device
    /// initialisation fails.
    pub async fn new(window: Arc<Window>) -> Result<Self> {
        let size = window.inner_size();

        let instance = Instance::new(InstanceDescriptor {
            backends: Backends::all(),
            ..InstanceDescriptor::new_without_display_handle()
        });

        let surface = instance.create_surface(window.clone())?;

        let adapter = instance
            .request_adapter(&RequestAdapterOptions {
                power_preference: PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            })
            .await
            .map_err(|e| anyhow::anyhow!("Failed to find suitable GPU adapter: {e}"))?;

        tracing::info!("GPU: {}", adapter.get_info().name);

        let (device, queue) = adapter
            .request_device(&DeviceDescriptor {
                label: Some("ALICE-View Device"),
                required_features: Features::empty(),
                required_limits: Limits::default(),
                memory_hints: wgpu::MemoryHints::default(),
                ..Default::default()
            })
            .await?;

        let surface_caps = surface.get_capabilities(&adapter);
        let surface_format = surface_caps
            .formats
            .iter()
            .find(|f| f.is_srgb())
            .copied()
            .unwrap_or(surface_caps.formats[0]);

        let present_mode = if surface_caps.present_modes.contains(&PresentMode::Mailbox) {
            PresentMode::Mailbox
        } else {
            PresentMode::Fifo
        };

        let config = SurfaceConfiguration {
            usage: TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width: size.width,
            height: size.height,
            present_mode,
            alpha_mode: surface_caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
            color_space: wgpu::SurfaceColorSpace::default(),
        };
        surface.configure(&device, &config);

        // Create both pipelines
        let procedural_pipeline = ProceduralPipeline::new(&device, surface_format);
        let sdf_pipeline = SdfPipeline::new(&device, surface_format);

        let egui_ctx = egui::Context::default();
        let viewport_id = egui_ctx.viewport_id();
        let egui_state =
            egui_winit::State::new(egui_ctx.clone(), viewport_id, &window, None, None, None);
        let egui_renderer = egui_renderer(&device, surface_format);

        Ok(Self {
            surface,
            device,
            queue,
            config,
            size,
            procedural_pipeline,
            sdf_pipeline,
            egui_renderer,
            egui_state,
            egui_ctx,
            start_time: std::time::Instant::now(),
            window,
        })
    }

    pub fn resize(&mut self, new_size: PhysicalSize<u32>) {
        if new_size.width > 0 && new_size.height > 0 {
            self.size = new_size;
            self.config.width = new_size.width;
            self.config.height = new_size.height;
            self.surface.configure(&self.device, &self.config);
        }
    }

    pub const fn egui_ctx(&self) -> &egui::Context {
        &self.egui_ctx
    }

    /// Forward a winit window event to egui for input processing
    pub fn on_window_event(&mut self, event: &WindowEvent) -> egui_winit::EventResponse {
        self.egui_state.on_window_event(&self.window, event)
    }

    /// Rebuild SDF pipeline with dynamic WGSL shader from .asdf file
    ///
    /// This allows loading arbitrary SDF trees and rendering them in real-time.
    pub fn rebuild_sdf_pipeline_with_wgsl(&mut self, sdf_wgsl: &str) {
        tracing::info!("Rebuilding SDF pipeline with dynamic shader...");
        self.sdf_pipeline = self
            .sdf_pipeline
            .rebuild_with_dynamic_sdf(&self.device, sdf_wgsl);
        tracing::info!("SDF pipeline rebuilt successfully");
    }

    /// Check if dynamic SDF is currently loaded
    // Available for external library consumers and future UI status indicators.
    #[allow(dead_code)]
    pub const fn has_dynamic_sdf(&self) -> bool {
        self.sdf_pipeline.has_dynamic_sdf()
    }

    /// Capture screenshot of the current frame
    ///
    /// # Errors
    ///
    /// Returns an error if the GPU buffer mapping fails or the image cannot be
    /// saved to disk.
    pub fn capture_screenshot(&self) -> Result<()> {
        let width = self.size.width;
        let height = self.size.height;

        // Create a texture to copy into
        let _texture = self.device.create_texture(&TextureDescriptor {
            label: Some("Screenshot Texture"),
            size: Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: self.config.format,
            usage: TextureUsages::COPY_DST | TextureUsages::COPY_SRC,
            view_formats: &[],
        });

        let bytes_per_pixel = 4u32;
        let unpadded_bytes_per_row = width * bytes_per_pixel;
        let align = COPY_BYTES_PER_ROW_ALIGNMENT;
        let padded_bytes_per_row = unpadded_bytes_per_row.div_ceil(align) * align;

        let buffer = self.device.create_buffer(&BufferDescriptor {
            label: Some("Screenshot Buffer"),
            size: (padded_bytes_per_row * height) as u64,
            usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        // Get current surface texture and copy
        let Acquired::Texture(output) = acquire(&self.surface, &self.device, &self.config)? else {
            anyhow::bail!("screenshot: the window is not visible");
        };
        let mut encoder = self
            .device
            .create_command_encoder(&CommandEncoderDescriptor {
                label: Some("Screenshot Encoder"),
            });

        encoder.copy_texture_to_buffer(
            TexelCopyTextureInfo {
                texture: &output.texture,
                mip_level: 0,
                origin: Origin3d::ZERO,
                aspect: TextureAspect::All,
            },
            TexelCopyBufferInfo {
                buffer: &buffer,
                layout: TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );

        self.queue.submit(std::iter::once(encoder.finish()));

        // Read buffer
        let buffer_slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        buffer_slice.map_async(MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        self.device.poll(wgpu::PollType::wait_indefinitely())?;
        rx.recv()??;

        let data = buffer_slice.get_mapped_range()?;

        // Remove padding
        let mut pixels = Vec::with_capacity((width * height * bytes_per_pixel) as usize);
        for row in 0..height {
            let start = (row * padded_bytes_per_row) as usize;
            let end = start + (width * bytes_per_pixel) as usize;
            pixels.extend_from_slice(&data[start..end]);
        }
        drop(data);
        buffer.unmap();
        self.queue.present(output);

        // Save to file
        let now = alice_ephemeris::time::Timestamp::from_system_time(std::time::SystemTime::now());
        // no offset from the OS (a time zone it cannot read) is read as UTC
        let offset = alice_ephemeris::time::UtcOffsetAt::utc_offset_at(
            &alice_ephemeris::time::OsLocalZone,
            now,
        )
        .unwrap_or(0);
        let timestamp = screenshot_file_name(now.unix_seconds(), offset)?;
        let filename = format!("alice-view_{timestamp}.png");

        // Try Desktop, then current dir
        let save_path = dirs::desktop_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(&filename);

        if let Some(img) = RgbaImage::from_raw(width, height, pixels) {
            img.save(&save_path)?;
            tracing::info!("Screenshot saved: {}", save_path.display());
        }

        Ok(())
    }

    /// Render a frame, or report why none was drawn ([`FrameOutcome`]).
    ///
    /// # Errors
    ///
    /// Returns an error if the surface is lost or the GPU reports a validation
    /// error while acquiring the surface texture.
    pub fn render(
        &mut self,
        state: &mut ViewerState,
        decoder: &Decoder,
        ui: &mut Ui,
    ) -> Result<FrameOutcome> {
        let output = match acquire(&self.surface, &self.device, &self.config)? {
            Acquired::Texture(t) => t,
            Acquired::Occluded => return Ok(FrameOutcome::Occluded),
            Acquired::TimedOut => return Ok(FrameOutcome::TimedOut),
        };

        let view = output
            .texture
            .create_view(&TextureViewDescriptor::default());

        let mut encoder = self
            .device
            .create_command_encoder(&CommandEncoderDescriptor {
                label: Some("Render Encoder"),
            });

        let time = self.start_time.elapsed().as_secs_f32();
        let resolution = [self.size.width as f32, self.size.height as f32];

        // Update appropriate pipeline uniforms based on render mode
        match state.render_mode {
            RenderMode::Procedural2D => {
                self.procedural_pipeline
                    .update_uniforms(&self.queue, state, time, resolution);
            }
            RenderMode::Sdf3D => {
                let scene_id = ui.sdf_scene_id();
                self.sdf_pipeline
                    .update_uniforms(&self.queue, state, time, resolution, scene_id);
            }
        }

        {
            let mut render_pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("Main Render Pass"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Clear(Color::BLACK),
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            // Render with appropriate pipeline
            match state.render_mode {
                RenderMode::Procedural2D => {
                    self.procedural_pipeline
                        .render(&mut render_pass, state, decoder);
                }
                RenderMode::Sdf3D => {
                    self.sdf_pipeline.render(&mut render_pass);
                }
            }
        }

        let screen_descriptor = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.size.width, self.size.height],
            pixels_per_point: 1.0,
        };

        // Collect accumulated input events and feed them to egui
        let raw_input = self.egui_state.take_egui_input(&self.window);
        let full_output = ui.render(&self.egui_ctx, state, raw_input);

        // Destructure to avoid partial-move issues
        let egui::FullOutput {
            platform_output,
            textures_delta,
            shapes,
            pixels_per_point,
            ..
        } = full_output;

        let extra_cmds = paint_egui(
            &mut self.egui_renderer,
            &self.device,
            &self.queue,
            &mut encoder,
            &view,
            &self.egui_ctx,
            EguiFrame {
                textures_delta,
                shapes,
                pixels_per_point,
                screen: &screen_descriptor,
            },
        );

        // Handle cursor changes, clipboard, etc.
        self.egui_state
            .handle_platform_output(&self.window, platform_output);

        // Submit extra command buffers from egui paint callbacks first, then main encoder
        self.queue.submit(
            extra_cmds
                .into_iter()
                .chain(std::iter::once(encoder.finish())),
        );
        self.queue.present(output);

        Ok(FrameOutcome::Drawn)
    }
}

/// One egui frame's output to draw: the texture changes, the shapes and the screen they are laid out on
pub(crate) struct EguiFrame<'a> {
    pub textures_delta: egui::TexturesDelta,
    pub shapes: Vec<egui::epaint::ClippedShape>,
    pub pixels_per_point: f32,
    pub screen: &'a egui_wgpu::ScreenDescriptor,
}

/// Draw one egui frame over what `view` already holds (load, not clear): apply the texture changes in the
/// order egui recorded them per texture, upload the buffers, draw, then free the textures egui released.
/// Shared by the window and the offscreen paths so the offscreen golden covers this code. Returns the command
/// buffers egui's paint callbacks recorded, which go to the queue before `encoder`
pub(crate) fn paint_egui(
    egui_renderer: &mut egui_wgpu::Renderer,
    device: &Device,
    queue: &Queue,
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    ctx: &egui::Context,
    frame: EguiFrame<'_>,
) -> Vec<wgpu::CommandBuffer> {
    let EguiFrame {
        mut textures_delta,
        shapes,
        pixels_per_point,
        screen,
    } = frame;
    let clipped_primitives = ctx.tessellate(shapes, pixels_per_point);
    // drained, not borrowed: egui 0.38 asserts (debug builds) that a TexturesDelta is emptied before it drops
    for (id, image_deltas) in textures_delta.set.drain() {
        // in the order egui recorded them for this texture
        for image_delta in &image_deltas {
            egui_renderer.update_texture(device, queue, id, image_delta);
        }
    }
    let extra_cmds =
        egui_renderer.update_buffers(device, queue, encoder, &clipped_primitives, screen);
    {
        // egui-wgpu draws into a RenderPass<'static>; forget_lifetime() gives one
        let mut render_pass = encoder
            .begin_render_pass(&RenderPassDescriptor {
                label: Some("egui Render Pass"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            })
            .forget_lifetime();
        egui_renderer.render(&mut render_pass, &clipped_primitives, screen);
    }
    for id in std::mem::take(&mut textures_delta.free) {
        egui_renderer.free_texture(&id);
    }
    extra_cmds
}

/// The egui renderer the viewer uses, for a target in `format`
pub(crate) fn egui_renderer(device: &Device, format: wgpu::TextureFormat) -> egui_wgpu::Renderer {
    egui_wgpu::Renderer::new(
        device,
        format,
        egui_wgpu::RendererOptions {
            msaa_samples: 1,
            depth_stencil_format: None,
            dithering: false,
            ..Default::default()
        },
    )
}

/// A screenshot time that has no `YYYYMMDD_HHMMSS` name: outside the `Timestamp` range, or a
/// local year outside 0..=9999
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenshotTimeOutOfRange {
    /// Seconds since 1970-01-01T00:00:00Z
    pub unix_secs: i64,
    /// The UTC offset (seconds east) the name was asked for
    pub offset_secs: i32,
}

impl std::fmt::Display for ScreenshotTimeOutOfRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "screenshot time {} s at offset {} s has no YYYYMMDD_HHMMSS name",
            self.unix_secs, self.offset_secs
        )
    }
}

impl std::error::Error for ScreenshotTimeOutOfRange {}

/// The local wall-clock time of the instant `unix_secs` at the UTC offset `offset_secs` (seconds
/// east) as `YYYYMMDD_HHMMSS`, the time stamp of a screenshot file name. An offset of a day or more
/// is not a time zone offset and is read as UTC.
///
/// # Errors
///
/// [`ScreenshotTimeOutOfRange`] when the time is outside the `Timestamp` range or its local year is
/// outside 0..=9999.
fn screenshot_file_name(
    unix_secs: i64,
    offset_secs: i32,
) -> Result<String, ScreenshotTimeOutOfRange> {
    let offset = if offset_secs.unsigned_abs() >= 86_400 {
        0
    } else {
        offset_secs
    };
    let out = ScreenshotTimeOutOfRange {
        unix_secs,
        offset_secs,
    };
    // the instant moved by the offset, written in UTC, is the local wall-clock time
    let local = alice_ephemeris::time::Timestamp::from_unix(unix_secs, 0)
        .and_then(|t| t.checked_plus_seconds(i64::from(offset)))
        .ok_or(out)?;
    // `YYYYMMDDTHHMMSSZ` only for years 0..=9999 (other years carry a sign and more digits)
    let compact = local.compact().to_string();
    match (compact.get(0..8), compact.get(8..9), compact.get(9..15)) {
        (Some(day), Some("T"), Some(time)) if compact.len() == 16 => Ok(format!("{day}_{time}")),
        _ => Err(out),
    }
}

#[cfg(test)]
mod screenshot_name_tests {
    use super::{screenshot_file_name, ScreenshotTimeOutOfRange};

    // oracle: Python's datetime.fromtimestamp(s, timezone(timedelta(seconds=o))).strftime("%Y%m%d_%H%M%S"),
    // computed outside this crate (an offset of a day or more read as UTC)
    #[test]
    fn names_for_fixed_instants_and_offsets() {
        for (secs, offset, want) in [
            (0, 0, "19700101_000000"),
            (1_795_665_600, 32_400, "20261126_130000"),
            (1_795_665_600, -18_000, "20261125_230000"),
            (1_764_115_199, 0, "20251125_235959"),
            (1_764_115_199, 1, "20251126_000000"),
            (951_782_399, 32_400, "20000229_085959"),
            (-1, 0, "19691231_235959"),
            (253_402_300_799, 0, "99991231_235959"),
            (1_795_665_600, 86_400, "20261126_040000"),
            (1_795_665_600, -86_400, "20261126_040000"),
        ] {
            assert_eq!(
                screenshot_file_name(secs, offset).as_deref(),
                Ok(want),
                "{secs} at {offset}"
            );
        }
    }

    #[test]
    fn times_with_no_name_are_errors() {
        for (secs, offset) in [
            // 10000-01-01T00:00:00Z and the last second of year -1: a year a name cannot carry
            (253_402_300_800, 0),
            (253_402_300_799, 1),
            (-62_167_219_201, 0),
            // outside the Timestamp range, and an offset that steps out of it
            (i64::MAX, 0),
            (i64::MIN, 0),
            (alice_ephemeris::time::Timestamp::MAX.unix_seconds(), 3600),
        ] {
            assert_eq!(
                screenshot_file_name(secs, offset),
                Err(ScreenshotTimeOutOfRange {
                    unix_secs: secs,
                    offset_secs: offset,
                }),
                "{secs} at {offset}"
            );
        }
        // the first second of year 0 still has a name
        assert_eq!(
            screenshot_file_name(-62_167_219_200, 0).as_deref(),
            Ok("00000101_000000")
        );
    }
}
