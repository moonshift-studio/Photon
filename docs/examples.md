# Examples

The repository ships four examples. Each demonstrates a different integration
level.

## `examples/minimal_player.rs`

The smallest windowed player: it just forwards the path to the built-in windowed
loop.

```powershell
cargo run --release --features "ffmpeg audio vulkan" --example minimal_player -- "video.mp4"
```

```rust
fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("usage: minimal_player <file>");
    media_playback_engine::player::run_windowed(path)
}
```

Use this when you want a working window and controls without writing any
wiring. See [cli.md](cli.md) for controls.

## `examples/events_cli.rs`

Headless event/metadata demo: no window, runs for at most 30 seconds, reports
position once per second, and prints events.

```powershell
cargo run --release --features "ffmpeg audio" --example events_cli -- "video.mp4"
```

What it shows:

- `EngineBuilder::with_ffmpeg_cpal_audio_output`
- `runtime.subscribe()`
- `runtime.load` / `set_volume` / `play`
- Handling `SourceInfo`, `StateChanged`, `Seeked`, `LoadFailed`,
  `WorkerError`, `SubtitleCue`/`SubtitleCleared`, `Buffering`
- Draining leftover events after `Ended`

Use this as the template for a CLI, daemon, or test harness.

## `examples/present_bench.rs`

Performance harness for the offscreen CPU RGBA conversion path: runs the full
pipeline (audio + decode) with a custom renderer that measures per-frame
conversion time and delivered frames per second. The windowed Vulkan presenter
no longer uses this converter - it samples YUV and tone-maps on the GPU - so
use this harness to profile the offscreen/embedding path and decode throughput.

```powershell
cargo run --release --features "ffmpeg audio" --example present_bench -- "video.mp4" [width] [height] [nearest]
```

Defaults to 1280x720 bilinear. Use it to check that decode/demux (not the
offscreen conversion) is the bottleneck when playback looks slow.

## `examples/offscreen_dump.rs`

The offscreen embedding reference: decodes frames and writes them as BMP files
using only the library API — **no window and no Vulkan**.

```powershell
cargo run --release --features ffmpeg --example offscreen_dump -- "video.mp4" [max-frames]
```

What it shows:

- `LatestFrameRenderer::new(|| {})` + `LatestFrameSlot`
- `PipelineBackends::ffmpeg_with_null_renderer()` with a custom renderer
- `RgbaConverter::new(RgbaConfig { width, height, .. })`
- `converter.convert(&frame)` returning RGBA bytes
- Writing a 32bpp BMP without external crates

Output goes to `offscreen_dump_out/` in the current directory.

This is the exact pattern for wgpu, egui, SDL, or any texture-uploading UI.

## Common embedding patterns

### Headless with audio

```rust
let mut runtime = EngineBuilder::new()
    .with_ffmpeg_cpal_audio_output(CpalAudioOutputConfig::default())
    .build()?;
```

### Decode only (no audio, no renderer output)

```rust
let mut runtime = EngineBuilder::new()
    .with_backends(PipelineBackends::ffmpeg_with_null_renderer())
    .with_renderer(Box::new(my_probe_renderer))
    .build()?;
```

### Custom window with the built-in Vulkan presenter

```rust
let mut presenter = VulkanPresentRenderer::new(&window, VulkanPresentConfig::default())?;
// redraw:
if let Some(frame) = slot.take() {
    presenter.present_frame(&frame)?;
}
```

### Your own GPU texture upload

Use `LatestFrameRenderer`/`LatestFrameSlot` + `RgbaConverter` (see
`offscreen_dump`), or take `RenderFrame.planes` directly if your GPU path can
sample YUV.

## Next steps

- [engine.md](engine.md) — runtime API
- [renderer.md](renderer.md) — rendering options
- [events.md](events.md) — event surface
