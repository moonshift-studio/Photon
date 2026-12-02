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
| HDR | Tone-mapped (BT.2390) to SDR in the CPU path; no MaxCLL/MaxFALL parsing, fixed 1000-nit source assumption |
| Hardware decode | None (software only); `ffmpeg-next` 9.x lacks hwaccel context access |
| Network | Disabled in the current FFmpeg build (`CONFIG_NETWORK 0`) |
| 10-bit | Downconverted to 8-bit YUV420P before conversion |
| Subtitles | Text/ASS events only; no rendering, bitmap skipped |
| Audio | F32 devices only; no runtime track switching (selection applies at load) |
| Platform | Windowed/Vulkan path is Win32-only |
| Packaging | Manual FFmpeg DLL deployment; no installer |
| API stability | v0.1, pre-1.0, edition 2024 |
| Licensing | LGPL build (no GPL/nonfree), dynamic DLLs — comply with LGPL notices/relinking |
| Performance | CPU YUV→RGBA, per-stage copies, single-threaded per stage; HDR tone mapping adds float-math cost per pixel |

## Detailed limitations

### Video

- Native output pixel formats: YUV420P and NV12 only. Everything else is
  converted to 8-bit YUV420P.
- HDR10/HLG are tone-mapped to SDR with the BT.2390 EETF (BT.2020 → BT.709
  gamut, sRGB encode) in the CPU converter. Mastering metadata (MaxCLL,
  MaxFALL) is not parsed; both transfers assume a 1000 cd/m² source peak, and
  tone mapping happens in 8-bit YUV after decode.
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
- YUV→RGBA conversion is CPU-side; a GPU YUV path (`VulkanRenderer` scaffold)
  exists but is not wired into the presenter.
- `VulkanRenderer` is a planning/scaffold path, not the current present path.
- HDR tone mapping is CPU float math (roughly 10 transcendental ops per
  pixel); fine for 1080p with the row-parallel converter, noticeable for 4K.

### Demuxer

- One stream per kind (video/audio/subtitle), selectable at load.
- No playlist, no adaptive streaming.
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
   1000-nit source assumption, and move tone mapping to the (planned) GPU
   sampling path.
3. **Runtime track switching** — apply `StreamSelection` mid-playback with
   pipeline flush, instead of at load time.
4. **Subtitle rendering** — schedule and draw cues (including ASS styling).

## Suggested additions for a production player

- Packaging: bundle FFmpeg DLLs, add an installer, verify LGPL compliance.
- Enable FFmpeg network protocols if remote playback is needed.
- Add hardware decode and/or a GPU YUV sampling path.
- Implement subtitle rendering (including ASS styling) or integrate a renderer.
- Broaden platform support (D3D11/Metal/wgpu presenter).
- Expand integration tests (codecs, containers, seek accuracy, long-running,
  HDR sources, multi-track selection).
- Define an API stability/compatibility plan (semver post-1.0).
