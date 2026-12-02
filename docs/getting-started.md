# Getting Started

## Requirements

- Rust 1.85+ (edition 2024)
- Windows for the windowed/Vulkan path. The library core and offscreen
  converter are platform independent.
- For the `ffmpeg` feature:
  - FFmpeg development libraries (headers, libs, `.pc` files)
  - `pkg-config`
  - LLVM / `libclang.dll` (required by `ffmpeg-sys-next` bindgen)
- For the `vulkan` feature: a Vulkan-capable GPU driver / `vulkan-1.dll`
- For the `audio` feature: a working output device

The recommended Windows setup is [vcpkg](https://github.com/microsoft/vcpkg):

```powershell
vcpkg install ffmpeg:x64-windows
vcpkg integrate install
winget install -e --id LLVM.LLVM
```

Then set the environment for the current shell using the bundled helper:

```powershell
cd "C:\Users\Alpha\Desktop\Video Rendering Pipeline"
. .\scripts\dev-env.ps1
```

`scripts/dev-env.ps1` sets:

- `VCPKG_ROOT` (defaults to `%USERPROFILE%\vcpkg`)
- `PKG_CONFIG_PATH` (vcpkg `lib/pkgconfig` and `debug/lib/pkgconfig`)
- `PATH` (adds `installed\x64-windows\bin` so FFmpeg DLLs are found at runtime)
- `LIBCLANG_PATH` (LLVM `bin`)

You can override any of these by setting them before dot-sourcing the script.

## Build

```powershell
# library only (no native deps)
cargo build

# FFmpeg backends
cargo build --features ffmpeg

# headless with audio
cargo build --features "ffmpeg audio"

# windowed player
cargo build --release --features "ffmpeg audio vulkan"
```

## Run

```powershell
# windowed (default when built with vulkan)
cargo run --release --features "ffmpeg audio vulkan" -- "C:\media\sample.mp4"

# terminal CLI
cargo run --release --features "ffmpeg audio vulkan" -- --cli "C:\media\sample.mp4"

# no vulkan build => CLI by default
cargo run --features "ffmpeg audio" -- "C:\media\sample.mp4"
```

Windowed controls: `Space` play/pause, `Left`/`Right` seek ∓/+5 s, `Q`/`Esc`
quit. See [cli.md](cli.md).

## Environment doctor

Inspect FFmpeg prerequisites:

```powershell
cargo run -- --doctor
```

The doctor checks:

- `VCPKG_ROOT` set and exists
- `pkg-config` on `PATH`
- `libavutil.pc` discoverable via `PKG_CONFIG_PATH`
- `libavutil.pc` discoverable under vcpkg `installed/x64-windows*`
- `libclang.dll` (via `LIBCLANG_PATH`, `PATH`, or common LLVM locations)
- Vulkan loader (`vulkan-1.dll`), when built with `vulkan`

Example output:

```text
Media Playback Engine doctor
Inspecting FFmpeg build prerequisites...

[OK] VCPKG_ROOT: set to C:\Users\Alpha\vcpkg
[OK] pkg-config: found version 0.29
[OK] PKG_CONFIG_PATH libavutil.pc: found at ...
[OK] vcpkg libavutil.pc: found at ...
[OK] libclang.dll: found at C:\Program Files\LLVM\bin\libclang.dll
[OK] vulkan loader: vulkan-1.dll loaded successfully
```

## Running a prebuilt binary

If `target\release\media_playback_engine.exe` already exists, run it directly.
It still needs the FFmpeg DLLs on `PATH`:

```powershell
. .\scripts\dev-env.ps1
.\target\release\media_playback_engine.exe "C:\media\sample.mp4"
```

Or add the DLL directory for that process only:

```powershell
$env:PATH = "C:\Users\Alpha\vcpkg\installed\x64-windows\bin;$env:PATH"
```

## Installing as a shell command

`cargo install` places the binary in `%USERPROFILE%\.cargo\bin`, which is on
`PATH`:

```powershell
. .\scripts\dev-env.ps1
cargo install --path . --locked --features "ffmpeg audio vulkan"
```

Because the binary loads FFmpeg DLLs at runtime, create a small shim next to it
(`%USERPROFILE%\.cargo\bin\photon.cmd`) that scopes the DLL directory:

```bat
@echo off
setlocal
set "PATH=C:\Users\Alpha\vcpkg\installed\x64-windows\bin;%PATH%"
"%~dp0media_playback_engine.exe" %*
```

Then from any directory:

```powershell
photon --doctor
photon "D:\media\movie.mkv"
photon --cli "D:\media\movie.mp4"
```

## Next steps

- [features.md](features.md) — choose the right feature set
- [architecture.md](architecture.md) — understand the pipeline
- [engine.md](engine.md) — embed the runtime in your app
- [examples.md](examples.md) — copy a working integration
