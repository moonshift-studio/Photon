# Errors

All fallible engine operations return `media_playback_engine::Result<T>`,
defined as `std::result::Result<T, EngineError>`. Source: `src/error.rs`.

## `EngineError` variants

| Variant | Meaning | Typical cause |
| --- | --- | --- |
| `InvalidStateTransition { from, command }` | Command not allowed in the current state | `play()` from `Idle` without `load()` |
| `ChannelDisconnected { channel }` | A pipeline channel closed | A worker died or was shut down |
| `QueueFull { queue }` | Bounded queue rejected a push | Audio sink backpressure |
| `InvalidPlaybackRate { rate }` | Rate not finite or `≤ 0` | `set_playback_rate(0.0)` |
| `InvalidAudioConfig { reason }` | Invalid configuration | Zero queue/command capacity |
| `InvalidAudioChunk { reason }` | Malformed or mismatched audio | Rate/channel mismatch, bad buffer length |
| `Backend { component, message }` | Backend-specific failure | FFmpeg open/decode, CPAL device, Vulkan |
| `ThreadSpawn { worker, reason }` | Failed to spawn a worker thread | OS resource limits |
| `ThreadPanicked { worker }` | Worker thread panicked | Bug or FFmpeg crash |
| `WorkerFailed { worker, reason }` | Worker returned an error | Decode failure, channel loss |

`EngineError` implements `std::error::Error` via `thiserror`; messages are
human-readable.

## Runtime vs. events

Some failures are delivered as **events** rather than returned errors:

- Source open failure → `PlaybackEvent::LoadFailed` (the `load()` call itself
  succeeds because it only enqueues).
- Worker failure/panic mid-playback → `PlaybackEvent::WorkerError`.
- Seek failure → `LoadFailed` from the demuxer.

`load()` returning `Ok(())` does **not** mean the source opened. Always watch
for `SourceInfo` (success) or `LoadFailed` (failure), or check
`media_info()` after a short delay.

## Handling patterns

### Load

```rust
runtime.load(MediaSource::new(path))?;
match events.recv_timeout(Duration::from_secs(5)) {
    Ok(PlaybackEvent::SourceInfo(info)) => { /* success */ }
    Ok(PlaybackEvent::LoadFailed { source, message }) => {
        eprintln!("failed to load {source}: {message}");
    }
    Ok(_) => {}
    Err(_) => eprintln!("no load result within timeout"),
}
```

### Worker errors

```rust
if let PlaybackEvent::WorkerError { worker, message } = event {
    eprintln!("worker {worker} failed: {message}");
    // Optionally rebuild the runtime or fall back to another backend.
}
```

### Command errors

```rust
if let Err(err) = runtime.play() {
    match err {
        EngineError::InvalidStateTransition { .. } => {
            runtime.load(MediaSource::new(path))?;
            runtime.play()?;
        }
        other => return Err(other),
    }
}
```

### State recovery

- `LoadFailed` leaves the runtime usable; the previous state is preserved.
- `WorkerError` may leave a stage dead; a clean recovery is to `shutdown()` and
  build a new runtime.
- `pipeline_stats()` can distinguish source-bound vs decode-bound stalls.

## Panic isolation

Workers run under `catch_unwind`. A caught panic becomes
`EngineError::WorkerFailed { worker, reason: "panicked: <message>" }`, is
published as a `WorkerError` event, and is returned at `shutdown()`. If the
thread join itself fails (an unwind that escaped the catch), `shutdown()`
reports `EngineError::ThreadPanicked { worker }` instead.

## `shutdown()` errors

`shutdown()` joins every worker and returns the first error encountered.
`ChannelDisconnected` during shutdown is treated as benign. Calling it twice is
safe; `Drop` calls it automatically.
