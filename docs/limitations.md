# Limitations and Roadmap

This page collects current gaps and production-readiness notes.

## Production readiness

**Usable now** as a library/foundation, for internal tools, or for prototyping.

**Not yet production-ready** for a distributed consumer video player without
additional work.

### Strengths

- Clean event-driven control surface (`EngineRuntime`).
- Worker-per-stage threads with bounded channels and panic isolation.
- FFmpeg demux/decode, CPAL audio, Vulkan present.
- Feature-independent offscreen RGBA path with HDR (HDR10/HLG) tone mapping.
- Per-kind track selection and a full stream listing per source.
- Demuxed-bytes counter and rolling throughput estimate for buffering UIs.
- Single-open architecture for sources.
- Unit + integration tests, CI, environment doctor.

### Gaps to address before shipping

| Area | Current state |
| --- | --- |
| HDR | Tone-mapped (BT.2390) to SDR in the GPU shader (windowed) or CPU converter (offscreen); no MaxCLL/MaxFALL parsing, fixed 1000-nit source assumption |
| Hardware decode | None (software only); `ffmpeg-next` 9.x lacks hwaccel context access |
| Network | Disabled in the current FFmpeg build (`CONFIG_NETWORK 0`) |
| 10-bit | Downconverted to 8-bit YUV420P before conversion |
| Subtitles | Text/ASS events only; no rendering, bitmap skipped |
| Audio | F32 devices only; no runtime track switching (selection applies at load) |
| Platform | Windowed/Vulkan path is Win32-only |
| Packaging | Manual FFmpeg DLL deployment; no installer |
| API stability | v0.1, pre-1.0, edition 2024 |
| Licensing | LGPL build (no GPL/nonfree), dynamic DLLs — comply with LGPL notices/relinking |
| Performance | Windowed present does GPU YUV→RGB/scaling/HDR; offscreen `RgbaConverter` remains CPU-side. Decode is software, so the pipeline can still be decode-bound |

## Detailed limitations

### Video

- Native output pixel formats: YUV420P and NV12 only. Everything else is
  converted to 8-bit YUV420P.
- HDR10/HLG are tone-mapped to SDR with the BT.2390 EETF (BT.2020 → BT.709
  gamut, sRGB encode) in the GPU shader (windowed) or the CPU converter
  (offscreen). Mastering metadata (MaxCLL, MaxFALL) is not parsed; both
  transfers assume a 1000 cd/m² source peak, and tone mapping happens in 8-bit
  YUV after decode.
- No rotation metadata handling is surfaced (SAR is handled for letterboxing).
- Seek is keyframe-based and backward; frame-accurate seeks decode forward.

### Audio

- Output device must expose F32.
- Audio track selection happens at load (`StreamSelection`); there is no
  mid-playback switch.
- Playback rate mainly affects silent playback when audio drives the clock.

### Subtitles

- ASS cues expose raw dialogue lines (formatting tags included).
- Bitmap subtitles are skipped.
- Subtitle stream selection works at load, but cues are not scheduled/rendered
  beyond emission.

### Rendering

- Windowed presenter is Win32 + Vulkan only.
- The windowed presenter uploads Y/U/V (YUV420p) or Y/UV (NV12) planes and does
  YUV→RGB, scaling, letterboxing, HDR tone mapping, and sRGB encode in
  `present.wgsl` on the GPU. There is no CPU RGBA conversion or full-frame
  readback in that path.
- The shader is compiled to SPIR-V at build time (`build.rs` + `naga`), so no
  runtime shader compiler is needed.
- The offscreen `RgbaConverter` remains CPU-side by design for embedding into
  wgpu/egui/SDL, BMP dumps, and tests; `present_bench` measures that path.
- The presenter adapts to the swapchain format: UNORM targets get sRGB-encoded
  values from the shader, while `*_SRGB` targets get linear values so the
  hardware performs the encode once. UNORM formats are still preferred when
  available.
- `VulkanRenderer` in `vulkan_backend.rs` is a standalone upload-planning
  scaffold for consumers building their own GPU pipeline; the windowed
  presenter has its own complete GPU path and does not use it.
- HDR tone mapping assumes a fixed 1000 cd/m² source peak; MaxCLL/MaxFALL are
  not parsed (see [Video](#video)).
- Video decode is software-only, so moving conversion to the GPU removes the
  per-pixel CPU cost but not the decode cost; playback can still be decode-bound.
- The presenter requires a Vulkan device with graphics + present queues and
  `COLOR_ATTACHMENT` swapchain support; the offscreen GPU test skips itself when
  no such device is available (e.g. headless CI).

### Demuxer

- One stream per kind (video/audio/subtitle), selectable at load.
- Adaptive streaming: HLS master playlists are supported with quality-variant
  discovery and manual `switch_variant` switching. Network protocols are
  disabled in the current FFmpeg build, so adaptive sources are limited to
  local/file playlists until FFmpeg is rebuilt with network enabled; DASH is
  unsupported (`libxml2` is disabled); automatic bitrate switching is on the
  roadmap.
- Network protocols unavailable in the current build.

### API/operations

- Events are single-consumer per event (shared receiver); fan-out is your
  responsibility.
- Integration tests requiring real media are skipped without
  `MEDIA_PLAYBACK_TEST_MEDIA`.
- No installers or portable single-exe (FFmpeg is dynamically linked).

## Roadmap

1. **Hardware-accelerated decode** (NVDEC/D3D11VA) — currently blocked by
   `ffmpeg-next`; would require raw FFI to `AVCodecContext`.
2. **HDR mastering metadata** — surface MaxCLL/MaxFALL instead of the fixed
   1000-nit source assumption; windowed tone mapping already runs on the GPU.
3. **Runtime track switching** — apply `StreamSelection` mid-playback with
   pipeline flush, instead of at load time.
4. **Subtitle rendering** — schedule and draw cues (including ASS styling).
5. **Automatic adaptive bitrate switching** — HLS variant switching is manual
   today; add a throughput-driven ABR policy on top of `switch_variant`, plus
   audio-rendition (`EXT-X-MEDIA`) support and DASH sources.

## Suggested additions for a production player

- Packaging: bundle FFmpeg DLLs, add an installer, verify LGPL compliance.
- Enable FFmpeg network protocols if remote playback is needed.
- Add hardware decode (the windowed GPU YUV sampling path already exists).
- Implement subtitle rendering (including ASS styling) or integrate a renderer.
- Broaden platform support (D3D11/Metal/wgpu presenter).
- Expand integration tests (codecs, containers, seek accuracy, long-running,
  HDR sources, multi-track selection).
- Define an API stability/compatibility plan (semver post-1.0).
