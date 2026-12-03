# Core Types

Source: `src/core/`.

## `MediaTime`

A timestamp in microseconds on the media timeline.

```rust
pub struct MediaTime(i64);

impl MediaTime {
    pub const ZERO: Self;
    pub fn from_micros(micros: i64) -> Self;
    pub fn from_millis(millis: i64) -> Self;         // saturating multiply
    pub fn from_duration(duration: Duration) -> Self;
    pub fn as_micros(self) -> i64;
    pub fn as_duration(self) -> Option<Duration>;    // None if negative
    pub fn saturating_add_micros(self, delta: i64) -> Self;
}
```

- Ordered, hashable, `Copy`.
- Negative values are allowed internally (they can represent relative offsets),
  but `as_duration` returns `None` for negatives.
- Conversions saturate rather than panic.

## `Base` and `HasBase`

Every pipeline object carries provenance: a UUID v7 and creation timestamp.

```rust
pub struct Base {
    pub uuid: Uuid,
    pub created_at: OffsetDateTime,
}

impl Base {
    pub fn new() -> Self;
}

pub trait HasBase {
    fn base(&self) -> &Base;
}
```

`MediaSource`, `DemuxedPacket`, `DecodedVideoFrame`, `DecodedAudioFrame`, and
`RenderFrame` implement (or contain) `Base`. This is useful for logging,
correlating frames, and debugging.

## `StreamKind`

```rust
pub enum StreamKind {
    Video,
    Audio,
    Subtitle,
}
```

Used to route packets and identify frames. Only these three kinds are forwarded
by the demuxer; all other FFmpeg stream kinds are dropped.

## Video color and format enums

```rust
pub enum VideoPixelFormat {
    Yuv420p,
    Nv12,
}

pub enum ColorSpace {
    Bt601,
    Bt709,
    Bt2020,
}

pub enum ColorRange {
    Limited, // studio swing: Y 16..235, chroma 16..240
    Full,    // full swing: 0..255
}

pub enum ColorTransfer {
    Sdr,   // BT.709/BT.601 gamma or unspecified
    Hdr10, // SMPTE ST 2084 (PQ)
    Hlg,   // ARIB STD-B67
}
```

Notes:

- `ColorSpace` selects the YUV→RGB matrix in the GPU shader or offscreen converter.
- `ColorRange` distinguishes limited vs full luma range. Legacy `yuvj*` pixel
  formats imply full range.
- `ColorTransfer` flags HDR10/HLG sources; the GPU shader (windowed) and the
  offscreen converter tone-map them to SDR (BT.2390) by default. See
  [renderer.md](renderer.md) for `ToneMappingMode`.

## Mapping summary

| Enum | Produced from FFmpeg by |
| --- | --- |
| `VideoPixelFormat` | `YUV420P` / `NV12`; everything else converted to `YUV420P` |
| `ColorSpace` | BT.2020 → Bt2020; BT.601 family → Bt601; default Bt709 |
| `ColorRange` | JPEG/`YUVJ*` → Full; default Limited |
| `ColorTransfer` | PQ → Hdr10; HLG → Hlg; default Sdr |

See [decoder.md](decoder.md#color-metadata) for the exact source values.

## Prelude

```rust
pub use crate::core::{ColorRange, ColorSpace, MediaTime, VideoPixelFormat};
```

`StreamKind`, `ColorTransfer`, `Base`, and `HasBase` are available from
`media_playback_engine::core` but not all are in the prelude.
