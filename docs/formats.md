# Supported Formats

The engine delegates container and codec support to the linked FFmpeg build. It
does not maintain its own format allowlist. What works is exactly what FFmpeg
was compiled to support.

## This workspace's FFmpeg build

The local vcpkg build corresponds to **FFmpeg n9.1** (`x64-windows`) and has:

| Component | Count |
| --- | --- |
| Demuxers | 359 |
| Decoders | 482 |
| Muxers (not used for playback) | 185 |

Authoritative list: `vcpkg/buildtrees/ffmpeg/x64-windows-rel/config_components.h`
(`CONFIG_<NAME>_DEMUXER`, `CONFIG_<NAME>_DECODER`).

That covers essentially all common media. Representative support:

### Containers (demuxers)

MP4 / M4V / MOV, Matroska (MKV), WebM, AVI, FLV, MPEG-TS / MPEG-PS / MPEG,
WMV / ASF, OGG, MXF, NUT, 3GP, RM, GIF, SWF, `image2`, `concat`, plus hundreds
of niche and legacy formats.

### Video codecs (decoders)

H.264, HEVC/H.265, VP8, VP9, AV1, MPEG-1/2/4, ProRes, DNxHD, Theora, VC-1,
MJPEG, FFV1, Huffyuv, VVC, and many more.

### Audio codecs (decoders)

AAC, MP3, AC-3 / E-AC-3, Opus, Vorbis, FLAC, ALAC, PCM variants, DTS, TrueHD,
WMA, Speex, and many more.

### Subtitles

SRT, ASS/SSA, WebVTT, MicroDVD, SubViewer, text formats. Bitmap subtitles
(PGS, DVD, DVB) decode into RGBA `SubtitleCue::bitmap` payloads.

### Still images

PNG, JPEG, BMP, GIF, TIFF, WebP, PPM/PGM, EXR, PSD, and others via the image
demuxers. A still image behaves like a single-frame video (or an audio-less
source).

## Application-level constraints

Even when FFmpeg can decode a format, the engine imposes some rules:

### Video pixel formats

- Native renderer formats: **YUV420P** and **NV12** only.
- Every other decoded format is converted to 8-bit YUV420P with swscale
  (default `convert_to_yuv420p = true`). This includes 10-bit `yuv420p10le` and
  `P010`, which lose bit depth.
- If conversion is disabled and the format is unsupported, decoding fails with a
  backend error.

### Audio

- Any decodable audio codec is accepted.
- Audio is always resampled to **F32 planar** and then interleaved.
- The CPAL output device must expose an **F32** sample format. Devices that only
  offer other sample formats fail to initialize.

### Subtitles

- Text and ASS cues are delivered at their display time (scheduled against
  the playback clock); ASS formatting tags are stripped.
- Bitmap subtitles decode to RGBA images with frame placement.
- No on-screen subtitle rendering is provided (consumers draw cues
  themselves).

### HDR

- `Hdr10` (PQ) and `Hlg` transfer characteristics are detected and exposed on
  frames.
- The windowed GPU shader and the offscreen converter both tone-map to SDR
  (BT.2390 EETF, BT.2020 → BT.709, sRGB encode). The tone-mapping source peak
  comes from the frame's mastering metadata (MaxCLL preferred, else the ST
  2086 mastering display peak; MaxFALL is exposed alongside); sources without
  side data assume a 1000 cd/m² peak. Opt out with `ToneMappingMode::Clip`.

## Network and protocols

**This build has `CONFIG_NETWORK 0`.** Enabled protocols are local/pipe-style:

`ASYNC`, `CACHE`, `CONCAT`, `CONCATF`, `CRYPTO`, `DATA`, `FD`, `FILE`, `MD5`,
`PIPE`, `PROMPEG`, `SHARED`, `SUBFILE`, `TEE`, `WINDOWS_HANDLE`.

Consequences:

- Local files work.
- `pipe:`, `concat:`, `fd:`, `data:`, and similar work.
- `http://`, `https://`, `rtsp://`, `rtmp://`, `udp://`, HLS over HTTP, etc. do
  **not** work with this build, despite the API accepting a "URI" string.
- The HLS demuxer itself **is** compiled in, so adaptive streaming over local
  playlists works: an HLS master playlist on disk exposes every quality
  variant (`MediaInfo::variants`) and can be switched with
  `EngineRuntime::switch_variant` (see [demuxer.md](demuxer.md)).
- To enable network sources, rebuild FFmpeg with network support
  (`--enable-network` and the relevant protocols) and rebuild the crate.

## Verifying support

There is no `ffmpeg.exe` bundled, so to inspect supported formats directly you
must either:

1. Read `config_components.h` as above, or
2. Build FFmpeg with the `ffmpeg` tool and run `ffmpeg -formats` /
   `ffmpeg -decoders`.

The engine reports the concrete stream codec name in `MediaInfo` (for example
`h264`, `hevc`, `aac`) after a successful load.

## Known gaps

- No hardware-accelerated decode (NVDEC/D3D11VA) — software decode only.
- HDR sources without MaxCLL/mastering side data fall back to a 1000 cd/m²
  tone-mapping peak; MaxFALL is surfaced but not used for tone mapping.
- No network streaming in the current build.
- No on-screen subtitle rendering (cues are decoded, scheduled, and exposed;
  compositing/rasterizing them is the consumer's job).
