# Decoders

Decoders turn `DemuxedPacket`s into `DecodedVideoFrame`, `DecodedAudioFrame`, or
`SubtitleCue` events. FFmpeg implementations live in
`src/decoder/ffmpeg_backend.rs` (feature `ffmpeg`); traits and frame types live
in `src/decoder/mod.rs`.

## Frame types

### `DecodedVideoFrame`

```rust
pub struct DecodedVideoFrame {
    pub base: Base,
    pub stream_index: usize,
    pub stream_kind: StreamKind,
    pub pts: MediaTime,
    pub duration: Option<Duration>,
    pub width: u32,
    pub height: u32,
    pub pixel_format: VideoPixelFormat,
    pub color_space: ColorSpace,
    pub color_range: ColorRange,
    pub color_transfer: ColorTransfer,
    pub hdr_metadata: Option<HdrMetadata>,
    pub sample_aspect_ratio: (u32, u32),
    pub planes: VideoPlanes,
}
```

Construction: `DecodedVideoFrame::new(...)` (sets `base` automatically).

### Planes

```rust
pub struct VideoPlane {
    pub bytes: Arc<[u8]>,
    pub stride: usize,
}

pub enum VideoPlanes {
    Yuv420p { y: VideoPlane, u: VideoPlane, v: VideoPlane },
    Nv12 { y: VideoPlane, uv: VideoPlane },
}
```

Planes are owned copies (`Arc<[u8]>`), so frames are safe to move across
threads and outlive the decoder. `stride` is the source row stride in bytes.

### `DecodedAudioFrame`

```rust
pub struct DecodedAudioFrame {
    pub base: Base,
    pub stream_index: usize,
    pub stream_kind: StreamKind,
    pub pts: MediaTime,
    pub duration: Option<Duration>,
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Arc<[f32]>, // interleaved
}
```

- `DecodedAudioFrame::new(...)` validates nonzero sample rate/channels and that
  the sample buffer is divisible by the channel count.
- `frames()` returns samples per channel.
- Samples are **interleaved f32**.

## Video decoding

```rust
pub struct FfmpegVideoDecoderConfig {
    pub idle_wait: Duration,        // 4 ms
    pub convert_to_yuv420p: bool,   // true
    pub parameters_slot: Option<ParametersSlot>,
}
```

`FfmpegVideoDecoder::new(config)` / `default()`.

### Pixel formats

Only two decoded formats are passed through natively:

- `YUV420P` → `VideoPixelFormat::Yuv420p`
- `NV12` → `VideoPixelFormat::Nv12`

Every other FFmpeg pixel format is converted to 8-bit `YUV420P` with swscale
when `convert_to_yuv420p` is enabled (the default). This is how 10-bit sources
such as `yuv420p10le` and `P010` are supported — at the cost of bit depth.

If conversion is disabled and the format is unsupported, decoding fails with a
backend error.

### Color metadata

| Source | Mapped value |
| --- | --- |
| `BT2020NCL`, `BT2020CL` | `ColorSpace::Bt2020` |
| `BT470BG`, `SMPTE170M`, `FCC`, `SMPTE240M` | `ColorSpace::Bt601` |
| anything else | `ColorSpace::Bt709` |
| `JPEG` range, `YUVJ*` pixel formats | `ColorRange::Full` |
| otherwise | `ColorRange::Limited` |
| `SMPTE2084` (PQ) | `ColorTransfer::Hdr10` |
| `ARIB_STD_B67` (HLG) | `ColorTransfer::Hlg` |
| otherwise | `ColorTransfer::Sdr` |

HDR transfers are **detected and surfaced**; the GPU shader (windowed) and the
offscreen converter tone-map them to SDR by default (BT.2390 EETF — see
[renderer.md](renderer.md)). Opt out with `ToneMappingMode::Clip` if you want
to apply your own mapping.

### HDR mastering metadata

Per frame, the decoder reads the SMPTE ST 2086 and CTA-861.3 side data into
`hdr_metadata: Option<HdrMetadata>` (in cd/m², all fields `None` when absent):

| Source | Mapped value |
| --- | --- |
| `AV_FRAME_DATA_CONTENT_LIGHT_LEVEL` | `max_cll` (MaxCLL), `max_fall` (MaxFALL) |
| `AV_FRAME_DATA_MASTERING_DISPLAY_METADATA` | `mastering_max_luminance` (when `has_luminance`) |

Side data is read from the original decoded frame, so it survives the
YUV420P down-conversion. `source_peak_or(fallback)` picks the tone-mapping
peak (MaxCLL → mastering peak → fallback); the CPU converter and the GPU
shader both use it, with a 1000 cd/m² fallback for untagged sources.

### PTS and aspect ratio

- PTS comes from the frame timestamp, then the packet PTS, then zero.
- `sample_aspect_ratio` is the frame's SAR as `(num, den)`; `(1, 1)` if unset.

### Single-open path

If the demuxer published parameters for `(source_uri, stream_index)`, the
decoder builds its context with `Context::from_parameters`. Otherwise it reopens
the source. See [codec-parameters.md](codec-parameters.md).

## Audio decoding

```rust
pub struct FfmpegAudioDecoderConfig {
    pub idle_wait: Duration,              // 4 ms
    pub target_sample_rate: Option<u32>,  // None keeps source rate
    pub target_channels: Option<u16>,     // None keeps source layout
    pub parameters_slot: Option<ParametersSlot>,
}
```

- Any codec FFmpeg can decode is accepted.
- Output is always resampled to **F32 planar**, then interleaved for the sink.
- When `target_sample_rate` / `target_channels` are set (as the CPAL pipeline
  does), audio is resampled to the device configuration.
- Frames with an unspecified channel layout are normalized to a default layout
  for that channel count so swresample accepts them.
- Duration comes from the packet, or is computed from sample count and rate.

## Subtitle decoding

```rust
pub struct FfmpegSubtitleDecoder {
    pub parameters_slot: Option<ParametersSlot>,
}

impl FfmpegSubtitleDecoder {
    pub fn with_parameters_slot(slot: ParametersSlot) -> Self;
}
```

- Sends `DecodedSubtitleCue` values (cue plus source URI) into the runtime's
  cue channel; the subtitle scheduler publishes them at display time (see
  [events.md](events.md#subtitles)).
- Text rects are collected verbatim; ASS rects are reduced to dialogue text
  (prefix fields, `{\...}` override blocks, and escapes stripped).
- Bitmap rects (PGS, DVB, DVD) are converted to a packed RGBA8
  `SubtitleBitmap` using the rect's palette; multiple rects of one cue are
  composited into one image. Rects without pixels/palette are skipped with a
  log line.
- Empty/whitespace cues without a bitmap are dropped.
- Decode errors are logged to stderr and do not stop the stream (malformed
  lines are common).

The engine schedules cues but does not render them into video frames; see
[events.md](events.md#subtitles) and
[limitations.md](limitations.md#subtitles).

## Traits and noop decoders

```rust
pub trait VideoDecoderWorker: Send + 'static {
    fn run(self: Box<Self>, packet_rx, control_rx, frame_tx) -> Result<()>;
}

pub trait AudioDecoderWorker: Send + 'static {
    fn run(self: Box<Self>, packet_rx, control_rx, frame_tx) -> Result<()>;
}

pub trait SubtitleDecoderWorker: Send + 'static {
    fn run(self: Box<Self>, packet_rx, control_rx, cue_tx) -> Result<()>;
}
```

`NoopVideoDecoder`, `NoopAudioDecoder`, and `NoopSubtitleDecoder` drain packets
and respond to control messages. Use them when you want to replace a stage or
run a stage-less pipeline.

`DecoderControl` variants: `SetSource`, `Flush`, `FlushAndSync`, `Shutdown`.

## Custom decoder

Implement the relevant trait and supply it through `PipelineBackends`. Your
worker must:

1. Drain `control_rx` and handle `SetSource`/`Flush`/`FlushAndSync`/`Shutdown`.
2. Consume matching packets from `packet_rx`.
3. Push frames (video/audio) or send cues (subtitles).
4. Return `Ok(())` on shutdown and errors as `EngineError::Backend` /
   `ChannelDisconnected`.
