//! Headless embedding reference: decode a media file and dump frames as BMP
//! images using only the library API — no window, no Vulkan.
//!
//! This is the exact pattern an offscreen consumer (wgpu/egui/SDL overlay)
//! implements: build an engine with a `LatestFrameRenderer`, poll the slot,
//! convert through `RgbaConverter`, and upload the RGBA bytes wherever needed.
//!
//! ```powershell
//! cargo run --release --features ffmpeg --example offscreen_dump -- <media> [max-frames]
//! ```

#[cfg(feature = "ffmpeg")]
use media_playback_engine::{
    demuxer::MediaSource,
    engine::{EngineBuilder, PipelineBackends},
    events::PlaybackEvent,
    renderer::{LatestFrameRenderer, RgbaConfig, RgbaConverter},
};

fn main() {
    #[cfg(feature = "ffmpeg")]
    {
        if let Err(err) = run() {
            eprintln!("offscreen_dump failed: {err}");
            std::process::exit(1);
        }
    }

    #[cfg(not(feature = "ffmpeg"))]
    {
        eprintln!("build with --features ffmpeg to enable the offscreen demo");
    }
}

#[cfg(feature = "ffmpeg")]
fn run() -> anyhow::Result<()> {
    let mut args = std::env::args();
    let _binary = args.next();
    let Some(source) = args.next() else {
        eprintln!("usage: offscreen_dump <media-path> [max-frames]");
        std::process::exit(2);
    };
    let max_frames: usize = args
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(5);

    let (renderer, slot) = LatestFrameRenderer::new(|| {});
    let mut runtime = EngineBuilder::new()
        .with_backends(PipelineBackends::ffmpeg_with_null_renderer())
        .with_renderer(Box::new(renderer))
        .build()?;

    let events = runtime.subscribe();
    runtime.load(MediaSource::new(source))?;
    runtime.play()?;

    let output_dir = std::env::current_dir()?.join("offscreen_dump_out");
    std::fs::create_dir_all(&output_dir)?;

    let mut converter = RgbaConverter::new(RgbaConfig {
        width: 640,
        height: 360,
        ..RgbaConfig::default()
    })?;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut written = 0_usize;
    let mut ended = false;

    while written < max_frames && std::time::Instant::now() < deadline {
        while let Ok(event) = events.try_recv() {
            if matches!(event, PlaybackEvent::Ended) {
                ended = true;
            }
        }

        if let Some(frame) = slot.take() {
            let (width, height) = converter.size();
            let rgba = converter.convert(&frame)?;
            let path = output_dir.join(format!("frame_{written:04}.bmp"));
            write_bmp(&path, rgba, (width, height))?;
            println!("wrote {}", path.display());
            written += 1;
        } else if ended {
            break;
        } else {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    runtime.shutdown()?;
    println!("dumped {written} frames to {}", output_dir.display());
    Ok(())
}

/// Writes a 32bpp BI_RGB top-down BMP (negative height), zero dependencies.
#[cfg(feature = "ffmpeg")]
fn write_bmp(
    path: &std::path::Path,
    rgba: &[u8],
    (width, height): (u32, u32),
) -> anyhow::Result<()> {
    let pixel_bytes = rgba.len();
    let file_size = 54_u32 + pixel_bytes as u32;

    let mut bmp = Vec::with_capacity(54 + pixel_bytes);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes());
    bmp.extend_from_slice(&54_u32.to_le_bytes());
    bmp.extend_from_slice(&40_u32.to_le_bytes());
    bmp.extend_from_slice(&width.to_le_bytes());
    bmp.extend_from_slice(&(-(height as i32)).to_le_bytes());
    bmp.extend_from_slice(&1_u16.to_le_bytes());
    bmp.extend_from_slice(&32_u16.to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes());
    bmp.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes());
    bmp.extend_from_slice(rgba);

    std::fs::write(path, bmp)?;
    Ok(())
}
