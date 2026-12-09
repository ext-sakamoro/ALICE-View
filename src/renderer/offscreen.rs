//! Offscreen rendering: one frame of the viewer's scene drawn by the same pipelines into a texture and read
//! back as RGBA8, with no window and no surface. The window path can only be checked on a visible display
//! (an occluded window draws nothing); this path draws on any adapter, including a software one in CI.

use super::pipeline::{ProceduralPipeline, SdfPipeline};
use crate::app::{RenderMode, ViewerState};
use crate::decoder::Decoder;
use anyhow::{Context, Result};
use image::RgbaImage;
use wgpu::{
    Backends, BufferDescriptor, BufferUsages, Color, CommandEncoderDescriptor, DeviceDescriptor,
    Extent3d, Instance, InstanceDescriptor, LoadOp, MapMode, Operations, Origin3d, PowerPreference,
    RenderPassColorAttachment, RenderPassDescriptor, RequestAdapterOptions, StoreOp,
    TexelCopyBufferInfo, TexelCopyBufferLayout, TexelCopyTextureInfo, TextureAspect,
    TextureDescriptor, TextureDimension, TextureFormat, TextureUsages, TextureViewDescriptor,
    COPY_BYTES_PER_ROW_ALIGNMENT,
};

/// The colour format the frame is drawn in: the sRGB format the window picks on the platforms the viewer
/// runs on (the surface prefers an sRGB format), so the offscreen frame is encoded the same way
pub const OFFSCREEN_FORMAT: TextureFormat = TextureFormat::Rgba8UnormSrgb;

/// What to draw: the render mode, the viewer state its uniforms come from, the SDF scene, the size in pixels
/// and the time the shaders see
pub struct OffscreenFrame<'a> {
    pub mode: RenderMode,
    pub state: &'a ViewerState,
    pub scene_id: u32,
    pub width: u32,
    pub height: u32,
    pub time: f32,
}

/// Draw one frame offscreen and return its pixels (RGBA8, sRGB-encoded, rows top to bottom).
///
/// # Errors
///
/// Returns an error when the size is zero, when no GPU adapter (hardware or software) is available, or when
/// the device cannot be created or the read-back fails.
pub fn render_offscreen(frame: &OffscreenFrame<'_>) -> Result<RgbaImage> {
    let (width, height) = (frame.width, frame.height);
    anyhow::ensure!(
        width > 0 && height > 0,
        "offscreen frame size must be non-zero, got {width}x{height}"
    );

    let instance = Instance::new(InstanceDescriptor {
        backends: Backends::all(),
        ..InstanceDescriptor::new_without_display_handle()
    });
    let adapter = pollster::block_on(instance.request_adapter(&RequestAdapterOptions {
        power_preference: PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
        apply_limit_buckets: false,
    }))
    .context("no GPU adapter for the offscreen frame (hardware or software)")?;
    tracing::info!(
        "offscreen GPU: {} ({:?})",
        adapter.get_info().name,
        adapter.get_info().backend
    );
    let (device, queue) = pollster::block_on(adapter.request_device(&DeviceDescriptor {
        label: Some("ALICE-View Offscreen Device"),
        ..Default::default()
    }))?;

    let texture = device.create_texture(&TextureDescriptor {
        label: Some("Offscreen Target"),
        size: Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format: OFFSCREEN_FORMAT,
        usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&TextureViewDescriptor::default());

    #[allow(clippy::cast_precision_loss)]
    let resolution = [width as f32, height as f32];
    let procedural = ProceduralPipeline::new(&device, OFFSCREEN_FORMAT);
    let sdf = SdfPipeline::new(&device, OFFSCREEN_FORMAT);
    match frame.mode {
        RenderMode::Procedural2D => {
            procedural.update_uniforms(&queue, frame.state, frame.time, resolution)
        }
        RenderMode::Sdf3D => {
            sdf.update_uniforms(&queue, frame.state, frame.time, resolution, frame.scene_id)
        }
    }

    let bytes_per_pixel = 4u32;
    let unpadded = width * bytes_per_pixel;
    let padded = unpadded.div_ceil(COPY_BYTES_PER_ROW_ALIGNMENT) * COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = device.create_buffer(&BufferDescriptor {
        label: Some("Offscreen Read-back"),
        size: u64::from(padded) * u64::from(height),
        usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor {
        label: Some("Offscreen Encoder"),
    });
    {
        let decoder = Decoder::new();
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("Offscreen Pass"),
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
        match frame.mode {
            RenderMode::Procedural2D => procedural.render(&mut pass, frame.state, &decoder),
            RenderMode::Sdf3D => sdf.render(&mut pass),
        }
    }
    encoder.copy_texture_to_buffer(
        TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: Origin3d::ZERO,
            aspect: TextureAspect::All,
        },
        TexelCopyBufferInfo {
            buffer: &buffer,
            layout: TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(height),
            },
        },
        Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(std::iter::once(encoder.finish()));

    let slice = buffer.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device.poll(wgpu::PollType::wait_indefinitely())?;
    rx.recv()??;
    let data = slice.get_mapped_range()?;
    let mut pixels = Vec::with_capacity((unpadded * height) as usize);
    for row in 0..height {
        let start = (row * padded) as usize;
        pixels.extend_from_slice(&data[start..start + unpadded as usize]);
    }
    drop(data);
    buffer.unmap();
    RgbaImage::from_raw(width, height, pixels).context("offscreen read-back has the wrong length")
}

#[cfg(test)]
mod tests {
    //! Golden frames: the default scene of each mode drawn offscreen and compared with a stored PNG. Backends
    //! differ in the last bits of floating point (Metal on a Mac, a software Vulkan rasteriser in CI), so the
    //! comparison allows a small per-channel difference on a small share of pixels; a shader or pipeline change
    //! moves far more. `ALICE_VIEW_BLESS=1` rewrites the goldens. No adapter is a failure, not a skip.
    use super::*;

    const W: u32 = 160;
    const H: u32 = 96;
    /// a channel may differ by this much (8-bit) between backends
    const CHANNEL_TOLERANCE: u8 = 6;
    /// at most this share of pixels may exceed the channel tolerance
    const PIXEL_SHARE: f64 = 0.01;

    fn golden_path(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden")
            .join(format!("{name}.png"))
    }

    /// pixels over the tolerance and the largest channel difference
    fn diff(a: &RgbaImage, b: &RgbaImage) -> (usize, u8) {
        assert_eq!(
            a.dimensions(),
            b.dimensions(),
            "frame size differs from the golden"
        );
        let mut over = 0;
        let mut worst = 0u8;
        for (p, q) in a.pixels().zip(b.pixels()) {
            let d =
                p.0.iter()
                    .zip(q.0.iter())
                    .map(|(x, y)| x.abs_diff(*y))
                    .max()
                    .unwrap_or(0);
            worst = worst.max(d);
            if d > CHANNEL_TOLERANCE {
                over += 1;
            }
        }
        (over, worst)
    }

    fn check(name: &str, mode: RenderMode) {
        let state = ViewerState::new(mode, false);
        let img = render_offscreen(&OffscreenFrame {
            mode,
            state: &state,
            scene_id: 0,
            width: W,
            height: H,
            time: 1.25,
        })
        .expect("offscreen frame");
        // the frame is not empty: a pipeline that draws nothing leaves the clear colour (black) everywhere
        let distinct: std::collections::HashSet<[u8; 4]> = img.pixels().map(|p| p.0).collect();
        assert!(
            distinct.len() > 64,
            "{name}: only {} distinct colours, the frame is close to empty",
            distinct.len()
        );
        let path = golden_path(name);
        if std::env::var_os("ALICE_VIEW_BLESS").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            img.save(&path).unwrap();
            return;
        }
        let golden = image::open(&path)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
            .to_rgba8();
        let (over, worst) = diff(&img, &golden);
        #[allow(clippy::cast_precision_loss)]
        let share = over as f64 / f64::from(W * H);
        eprintln!("{name}: {over} of {} pixels over {CHANNEL_TOLERANCE} (largest channel difference {worst})", W * H);
        assert!(
            share <= PIXEL_SHARE,
            "{name}: {over} pixels ({:.2}%) differ by more than {CHANNEL_TOLERANCE}",
            share * 100.0
        );
    }

    #[test]
    fn offscreen_procedural_matches_golden() {
        check("procedural_2d", RenderMode::Procedural2D);
    }

    #[test]
    fn offscreen_sdf_matches_golden() {
        check("sdf_3d", RenderMode::Sdf3D);
    }

    #[test]
    fn offscreen_rejects_zero_size() {
        let state = ViewerState::new(RenderMode::Procedural2D, false);
        let e = render_offscreen(&OffscreenFrame {
            mode: RenderMode::Procedural2D,
            state: &state,
            scene_id: 0,
            width: 0,
            height: 4,
            time: 0.0,
        })
        .unwrap_err();
        assert!(e.to_string().contains("non-zero"), "{e}");
    }
}
