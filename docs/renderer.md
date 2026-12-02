# Rendering

The renderer stage consumes `RenderFrame`s. There are four ways to present them:

1. `VulkanPresentRenderer` — built-in Win32 Vulkan window (feature `vulkan`).
2. `LatestFrameRenderer` + `LatestFrameSlot` — hand the newest frame to your own
   presenter (any GPU API / UI toolkit).
3. `RgbaConverter` — convert a frame to an RGBA byte buffer for wgpu/egui/SDL.
4. `NullRenderer` — discard frames (headless).

Source: `src/renderer/`.

## `RenderFrame`

```rust
pub struct RenderFrame {
    pub base: Base,
    pub pts: MediaTime,
    pub duration: Option<Duration>,
    pub width: u32,
    pub height: u32,
    pub pixel_format: VideoPixelFormat,
    pub color_space: ColorSpace,
    pub color_range: ColorRange,
    pub color_transfer: ColorTransfer,
    pub sample_aspect_ratio: (u32, u32),
    pub planes: VideoPlanes,
}
```

`RenderFrame` is produced from `DecodedVideoFrame` via `From`. It carries only
the presentation fields (no stream index/kind).

## `VideoRenderer` trait

```rust
pub trait VideoRenderer: Send {
    fn upload_frame(&mut self, frame: RenderFrame) -> Result<()>;
    fn draw(&mut self) -> Result<()>;
}
```

The renderer worker calls `upload_frame` then `draw` for each frame
(`run_renderer_loop`). Supply your implementation with
`EngineBuilder::with_renderer(...)` or as part of `PipelineBackends`.

`NullRenderer` implements both as no-ops.

## Latest-frame proxy

For UI integrations where the renderer should never block the pipeline:

```rust
pub struct LatestFrameSlot { /* shared */ }

impl LatestFrameSlot {
    pub fn new() -> Self;
    pub fn take(&self) -> Option<RenderFrame>; // removes the newest frame
}

impl LatestFrameRenderer {
    pub fn new(wake: impl Fn() + Send + Sync + 'static)
        -> (Self, LatestFrameSlot);
    pub fn with_slot(
        slot: LatestFrameSlot,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self;
}
```

- The slot keeps only the **newest** frame; a slow presenter drops intermediate
  frames instead of falling behind.
- `wake` runs after every push — typically `window.request_redraw()` or
  `EventLoopProxy::send_event(...)`.
- Pair it with `EngineBuilder::with_renderer(Box::new(renderer))`; poll the slot
  from your redraw handler.

```rust
let (renderer, slot) = LatestFrameRenderer::new(move || {
    let _ = proxy.send_event(AppEvent::FrameReady);
});

let runtime = EngineBuilder::new()
    .with_renderer(Box::new(renderer))
    .with_ffmpeg_cpal_audio_output(CpalAudioOutputConfig::default())
    .build()?;

// redraw handler
if let Some(frame) = slot.take() {
    // upload with your own GPU code
}
```

## Offscreen RGBA conversion

`RgbaConverter` is feature independent and is also used by the Vulkan presenter.

```rust
pub struct RgbaConfig {
    pub width: u32,          // 1280
    pub height: u32,         // 720
    pub clear_color: [u8; 4],// [0, 0, 0, 255]
    pub scaling: ScalingMode,// Bilinear
    pub channel_order: ChannelOrder, // Bgra
    pub tone_mapping: ToneMappingMode, // Bt2390
}

impl RgbaConverter {
    pub fn new(config: RgbaConfig) -> Result<Self>;
    pub fn size(&self) -> (u32, u32);
    pub fn convert(&mut self, frame: &RenderFrame) -> Result<&[u8]>;
}

pub fn convert_frame_to_rgba(
    frame: &RenderFrame,
    width: u32,
    height: u32,
    scaling: ScalingMode,
) -> Result<Vec<u8>>;
```

Features:

- Letterboxes to preserve display aspect ratio (raw dimensions scaled by
  `sample_aspect_ratio`).
- `ScalingMode::Bilinear` (default, smoother) or `Nearest` (fastest).
- `ChannelOrder::Bgra` (default, matches `B8G8R8A8`) or `Rgba`
  (`R8G8B8A8`).
- HDR tone mapping for HDR10/HLG frames (see below); SDR frames always take
  the fast integer path.
- Caches scaling tables; rebuilding only happens when source dimensions,
  display width, or output size change.
- Row-parallel conversion for CPU scaling.
- `convert` returns a slice into an internal buffer; copy or upload it before
  the next call.

### HDR tone mapping

HDR10 (PQ) and HLG frames are mapped to SDR by default
(`ToneMappingMode::Bt2390`):

1. 8-bit YUV → linear BT.2020 via the PQ EOTF or the HLG inverse OETF + OOTF
   (gamma 1.2 at the 1000 cd/m² reference display).
2. BT.2390 EETF: highlights roll off from the 1000 cd/m² source peak toward a
   203 cd/m² target (BT.2408 reference white); mid-tones are untouched.
3. BT.2020 → BT.709 gamut conversion (BT.2020 sources only).
4. sRGB encode into the 8-bit output.

`ToneMappingMode::Clip` restores the legacy behavior (decode HDR samples like
SDR and clamp), which is useful for A/B comparisons. Notes:

- Mastering metadata (MaxCLL/MaxFALL) is not parsed; a 1000 cd/m² source peak
  is assumed for both HDR10 and HLG.
- The HDR path uses float math per pixel (~10 transcendental ops); the SDR
  path is unaffected.

Example: offscreen frames to wgpu/egui/SDL:

```rust
let mut converter = RgbaConverter::new(RgbaConfig {
    width: 1280,
    height: 720,
    ..RgbaConfig::default()
})?;

if let Some(frame) = slot.take() {
    let pixels = converter.convert(&frame)?;
    // texture.write(pixels) or egui::ColorImage::from_rgba_unmultiplied(...)
}
```

See `examples/offscreen_dump.rs` for a complete no-GPU example that writes BMP
files.

## Vulkan windowed presenter

Feature `vulkan`. Win32 only.

```rust
pub struct VulkanPresentConfig {
    pub vsync: bool,          // true
    pub clear_color: [u8; 4], // [0, 0, 0, 255]
    pub scaling: ScalingMode, // Bilinear
    pub tone_mapping: ToneMappingMode, // Bt2390
}

impl VulkanPresentRenderer {
    pub fn new(window: &impl HasWindowHandle, config: VulkanPresentConfig) -> Result<Self>;
    pub fn present_frame(&mut self, frame: &RenderFrame) -> Result<()>;
    pub fn resize(&mut self, width: u32, height: u32) -> Result<()>;
    pub fn presented_frames(&self) -> u64;
    pub fn extent(&self) -> vk::Extent2D;
    pub fn swapchain_format(&self) -> vk::Format;
}
```

How it works:

- Loads Vulkan, enables `VK_KHR_surface` + `VK_KHR_win32_surface`.
- Picks a physical device with graphics + present support (prefers discrete,
  then integrated).
- Creates a swapchain in `B8G8R8A8_UNORM/R8G8B8A8_UNORM/...` (preferred order),
  vsync via `FIFO` (or `MAILBOX`/`IMMEDIATE` when `vsync = false`).
- Converts YUV420p/NV12 to RGBA on the CPU with `RgbaConverter`, copies into a
  host-visible staging buffer, then `vkCmdCopyBufferToImage` + present.
- Handles `OUT_OF_DATE`/`SUBOPTIMAL` by recreating the swapchain.
- `Drop` waits for device idle and destroys all resources.

The ready-made windowed loop (`src/player.rs`) wires this to winit and the
engine. See [cli.md](cli.md) and [examples.md](examples.md).

### Limitations of the presenter

- Win32 window handles only; other platforms error with "requires a Win32
  window handle".
- YUV→RGBA conversion is CPU-side (row-parallel), then uploaded. There is no
  GPU YUV sampling path yet.
- HDR tone mapping runs on the CPU per frame (see above); no MaxCLL metadata.

## Vulkan renderer scaffold

`src/renderer/vulkan_backend.rs` (also feature `vulkan`) contains a retained
planning path for a future GPU-side YUV renderer:

- `VulkanRendererConfig`, `VulkanRenderer`
- `VulkanCommandBackend` trait, `NullVulkanBackend`
- `PlaneUploadPlan`, `PlaneUploadRecord`, `FrameUploadBatch`
- `ColorConversionUniform` (`from_frame` builds a YUV→RGB matrix)

`VulkanRenderer` implements `VideoRenderer`, builds upload plans and a color
conversion uniform, then delegates to a `VulkanCommandBackend`. The current
windowed presenter does **not** use this path; it exists for consumers building
a GPU YUV pipeline.

## Frame format support

The renderer accepts only the two native decoded formats:

- `VideoPixelFormat::Yuv420p` → `VideoPlanes::Yuv420p`
- `VideoPixelFormat::Nv12` → `VideoPlanes::Nv12`

Other source pixel formats are converted to YUV420P by the decoder before they
reach the renderer (see [decoder.md](decoder.md)).
