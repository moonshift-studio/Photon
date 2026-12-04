# Architecture

The engine is a pipeline of worker threads connected by bounded channels. A
control surface (`EngineRuntime`) sends commands and publishes events; your
application only talks to that surface.

## Data flow

```
MediaSource
   │
   ▼
┌────────────┐   DemuxedPacket   ┌──────────────────┐
│  Demuxer   │ ────────────────▶ │ demux dispatch   │
│ (1 thread) │                   │ (1 thread)       │
└────────────┘                   └───────┬──────────┘
                                         │ splits by StreamKind
              ┌──────────────────────────┼──────────────────────────┐
              ▼                          ▼                          ▼
      ┌────────────────┐        ┌────────────────┐         ┌────────────────┐
       │ Video decoder  │        │ Audio decoder  │         │ Subtitle worker│
      └───────┬────────┘        └───────┬────────┘         └───────┬────────┘
              │ DecodedVideoFrame        │ DecodedAudioFrame        │ DecodedSubtitleCue
              ▼                          ▼                          ▼
      ┌────────────────┐        ┌────────────────┐         ┌────────────────────┐
      │ Pacing engine  │        │ Audio sink     │         │ Subtitle scheduler │
      │ (MasterClock)  │        │ (CPAL/null)    │         │ (playback clock)   │
      └───────┬────────┘        └────────────────┘         └───────┬────────────┘
              │ RenderFrame                                        │ display-time cues
              ▼                                                    ▼
      ┌────────────────┐                                  ┌────────────────┐
      │   Renderer     │                                  │ Event pump     │
      │ (Vulkan/slot)  │                                  └───────┬────────┘
      └────────────────┘                                          │
                                                                  ▼
                                                          ┌────────────────┐
                                                          │ subscribers    │
                                                          │ (PlaybackEvent)│
                                                          └────────────────┘
```

## Threads

| Worker | Responsibility |
| --- | --- |
| demux-worker | Opens the source, probes metadata, emits packets, handles seek/EOF |
| demux-dispatch-worker | Routes packets to per-kind channels, drops stale-source packets |
| video-decoder-worker | Builds decoders from published parameters, decodes video |
| audio-decoder-worker | Decodes + resamples audio to the device configuration |
| subtitle-decoder-worker | Decodes text/bitmap subtitles into `DecodedSubtitleCue`s |
| subtitle-scheduler-worker | Schedules decoded cues against the playback clock and emits display-time `SubtitleCue`/`SubtitleCleared` events |
| audio-sink-worker | Pushes decoded audio to an `AudioFrameSink` |
| renderer-worker | Calls `VideoRenderer::upload_frame` + `draw` |
| engine-worker | Paces video against `MasterClock`, emits buffering events |
| event-pump | Forwards worker events and records end-of-stream |
| abr-worker | Optional: adaptive-bitrate supervisor that switches quality variants from measured source throughput (`RuntimeConfig::adaptive_bitrate`) |

All workers are spawned with panic isolation (`catch_unwind`). A panicking
worker becomes a `PlaybackEvent::WorkerError` and is reported again at
`shutdown()`. The `abr-worker` shares the runtime's control state
(`Arc<EngineControl>`) so it can execute position-preserving variant switches
itself; shutdown stops it first and joins it before signaling other workers.
See `src/engine/runtime.rs`.

## Channels

- Bounded command/control channels (capacity from `RuntimeConfig`).
- Bounded packet channels per stage (backpressure propagates upstream).
- Unbounded event channel (events must never block a worker).

`RuntimeConfig` controls capacities and idle waits. See
[engine.md](engine.md).

## Single-open architecture

Opening a network/remote source repeatedly is expensive. Instead:

1. The demuxer opens the source **once** per load.
2. It copies each stream's `AVCodecParameters` (including extradata) plus time
   base into a shared `ParametersSlot`.
3. Video/audio/subtitle decoders build their contexts from that slot with
   `Context::from_parameters`, without reopening the file.

The slot is keyed by `(source_uri, stream_index)` and prunes entries from other
sources on publish. When no slot is wired (custom backends), decoders fall back
to reopening the source. See [codec-parameters.md](codec-parameters.md).

## Control surface

`EngineRuntime` methods are safe to call from any thread and return quickly —
they enqueue commands. Commands:

- `load` → `Loading`
- `play` → `Playing`
- `pause` → `Paused`
- `seek` → `Seeking`
- `stop` → `Idle`
- `shutdown` → joins all workers (also runs from `Drop`)

`load`/`play`/`seek`/`stop` flush downstream queues so stale frames/audio don't
leak across transitions. See [engine.md](engine.md).

## A/V synchronization

- With audio: the CPAL callback re-anchors `MasterClock` from the audio PTS, so
  video follows audible content.
- Without audio: pacing falls back to the wall clock.
- The engine drops frames that arrive more than `drop_late_threshold` late and
  waits when they arrive early.

See [clock.md](clock.md).

## Rendering paths

| Path | Feature | Notes |
| --- | --- | --- |
| `VulkanPresentRenderer` | `vulkan` | GPU YUV sampling shader, rendered to a Win32 Vulkan swapchain |
| `LatestFrameRenderer` + `LatestFrameSlot` | none | Hands the newest `RenderFrame` to your own presenter |
| `RgbaConverter` | none | Converts to RGBA for wgpu/egui/SDL textures |
| `NullRenderer` | none | Discards frames (headless tests) |

`VulkanRenderer` in `src/renderer/vulkan_backend.rs` is a retained scaffold for
consumers building their own GPU YUV pipeline; the windowed presenter has its
own shader-based GPU path and does not use it.

See [renderer.md](renderer.md).
