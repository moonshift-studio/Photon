//! Ready-made windowed player loop built on the public library API.
//!
//! Consumers can use [`run_windowed`] directly, or treat [`windowed_player_app`]
//! as a reference implementation for wiring the engine into their own winit
//! application.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    audio::CpalAudioOutputConfig,
    core::MediaTime,
    demuxer::MediaSource,
    engine::{EngineBuilder, EngineRuntime, PipelineBackends},
    events::PlaybackEvent,
    renderer::{
        LatestFrameRenderer, LatestFrameSlot, RenderFrame, VulkanPresentConfig,
        VulkanPresentRenderer,
    },
};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::{ElementState, WindowEvent},
    event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy},
    keyboard::{KeyCode, PhysicalKey},
    window::{Window, WindowId},
};

#[derive(Debug, Clone, Copy)]
enum AppEvent {
    FrameReady,
}

struct WindowedApp {
    source: String,
    proxy: EventLoopProxy<AppEvent>,
    shared: LatestFrameSlot,
    events: Option<crossbeam_channel::Receiver<PlaybackEvent>>,
    window: Option<Arc<Window>>,
    renderer: Option<VulkanPresentRenderer>,
    runtime: Option<EngineRuntime>,
    last_frame: Option<RenderFrame>,
    playing: bool,
    frames_presented: u64,
    last_title_update: Instant,
}

impl WindowedApp {
    fn new(source: String, proxy: EventLoopProxy<AppEvent>, shared: LatestFrameSlot) -> Self {
        Self {
            source,
            proxy,
            shared,
            events: None,
            window: None,
            renderer: None,
            runtime: None,
            last_frame: None,
            playing: false,
            frames_presented: 0,
            last_title_update: Instant::now(),
        }
    }

    fn make_renderer(&self) -> LatestFrameRenderer {
        let proxy = self.proxy.clone();
        LatestFrameRenderer::with_slot(self.shared.clone(), move || {
            let _ = proxy.send_event(AppEvent::FrameReady);
        })
    }

    fn initialize(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        if self.window.is_some() {
            return Ok(());
        }

        let window = Arc::new(
            event_loop
                .create_window(
                    Window::default_attributes()
                        .with_title("Media Playback Engine")
                        .with_inner_size(PhysicalSize::new(1280, 720)),
                )
                .map_err(|err| format!("failed to create window: {err}"))?,
        );

        let renderer = VulkanPresentRenderer::new(window.as_ref(), VulkanPresentConfig::default())
            .map_err(|err| format!("failed to initialize Vulkan presenter: {err}"))?;

        let use_null_audio = std::env::var_os("MEDIA_PLAYBACK_NULL_AUDIO").is_some();

        let runtime = if use_null_audio {
            EngineBuilder::new()
                .with_backends(PipelineBackends::ffmpeg_with_null_renderer())
                .with_renderer(Box::new(self.make_renderer()))
                .build()
                .map_err(|err| format!("failed to initialize playback runtime: {err}"))?
        } else {
            match EngineBuilder::new()
                .with_renderer(Box::new(self.make_renderer()))
                .with_ffmpeg_cpal_audio_output(CpalAudioOutputConfig::default())
                .build()
            {
                Ok(runtime) => runtime,
                Err(audio_err) => {
                    eprintln!(
                        "audio output unavailable ({audio_err}); continuing with silent playback"
                    );
                    EngineBuilder::new()
                        .with_backends(PipelineBackends::ffmpeg_with_null_renderer())
                        .with_renderer(Box::new(self.make_renderer()))
                        .build()
                        .map_err(|err| format!("failed to initialize playback runtime: {err}"))?
                }
            }
        };

        runtime
            .load(MediaSource::new(self.source.clone()))
            .map_err(|err| format!("failed to load '{}': {err}", self.source))?;
        runtime
            .play()
            .map_err(|err| format!("failed to start playback: {err}"))?;

        self.playing = true;
        self.window = Some(window);
        self.renderer = Some(renderer);
        self.events = Some(runtime.subscribe());
        self.runtime = Some(runtime);
        self.update_title();
        self.request_redraw();

        Ok(())
    }

    fn request_redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn present_latest(&mut self) {
        // Drain worker failure notifications so they surface on stderr.
        if let Some(events) = self.events.as_ref() {
            while let Ok(event) = events.try_recv() {
                match event {
                    PlaybackEvent::WorkerError { worker, message } => {
                        eprintln!("worker '{worker}' failed: {message}");
                    }
                    PlaybackEvent::Ended => {
                        self.playing = false;
                        self.update_title();
                    }
                    _ => {}
                }
            }
        }

        let incoming = self.shared.take();
        let is_new_frame = incoming.is_some();
        if let Some(frame) = incoming {
            self.last_frame = Some(frame);
        }

        let Some(frame) = self.last_frame.as_ref() else {
            return;
        };

        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };

        match renderer.present_frame(frame) {
            Ok(()) => {
                if is_new_frame {
                    self.frames_presented = self.frames_presented.saturating_add(1);
                }
                if self.last_title_update.elapsed() >= Duration::from_millis(500) {
                    self.last_title_update = Instant::now();
                    self.update_title();
                }
            }
            Err(err) => eprintln!("windowed present error: {err}"),
        }
    }

    fn toggle_playback(&mut self) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };

        let result = if self.playing {
            runtime.pause()
        } else {
            runtime.play()
        };

        match result {
            Ok(()) => {
                self.playing = !self.playing;
                self.update_title();
            }
            Err(err) => eprintln!("playback command failed: {err}"),
        }
    }

    fn seek_relative(&self, delta_micros: i64) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };

        let mut target = runtime
            .clock()
            .current_pts()
            .saturating_add_micros(delta_micros)
            .max(MediaTime::ZERO);

        // Clamp to the media duration so seeking past the end lands on the
        // final frame instead of running the demuxer off the cliff.
        if let Some(duration) = runtime
            .media_info()
            .and_then(|info| info.duration())
            .filter(|duration| duration.as_micros() > 0)
        {
            target = target.min(duration);
        }

        if let Err(err) = runtime.seek(target) {
            eprintln!("seek failed: {err}");
            return;
        }

        let follow_up = if self.playing {
            runtime.play()
        } else {
            runtime.pause()
        };
        if let Err(err) = follow_up {
            eprintln!("post-seek state restore failed: {err}");
        }
    }

    fn update_title(&self) {
        let Some(window) = &self.window else {
            return;
        };

        let state = if self.playing { "playing" } else { "paused" };
        let _ = window.set_title(&format!(
            "Media Playback Engine | {state} | {} | {} frames",
            self.source, self.frames_presented
        ));
    }

    fn close(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(mut runtime) = self.runtime.take() {
            if let Err(err) = runtime.shutdown() {
                eprintln!("playback shutdown failed: {err}");
            }
        }

        self.renderer = None;
        self.window = None;
        event_loop.exit();
    }
}

impl Drop for WindowedApp {
    fn drop(&mut self) {
        if let Some(mut runtime) = self.runtime.take() {
            let _ = runtime.shutdown();
        }
        self.renderer = None;
        self.window = None;
    }
}

impl ApplicationHandler<AppEvent> for WindowedApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Err(err) = self.initialize(event_loop) {
            eprintln!("{err}");
            event_loop.exit();
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::FrameReady => self.present_latest(),
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(window) = self.window.as_ref() else {
            return;
        };

        if window.id() != window_id {
            return;
        }

        match event {
            WindowEvent::CloseRequested => self.close(event_loop),
            WindowEvent::Resized(size) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    if let Err(err) = renderer.resize(size.width, size.height) {
                        eprintln!("swapchain resize failed: {err}");
                    }
                }
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => self.present_latest(),
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state != ElementState::Pressed {
                    return;
                }

                match event.physical_key {
                    PhysicalKey::Code(KeyCode::Escape) | PhysicalKey::Code(KeyCode::KeyQ) => {
                        self.close(event_loop);
                    }
                    PhysicalKey::Code(KeyCode::Space) => self.toggle_playback(),
                    PhysicalKey::Code(KeyCode::ArrowRight) => self.seek_relative(5_000_000),
                    PhysicalKey::Code(KeyCode::ArrowLeft) => self.seek_relative(-5_000_000),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

/// Opens a window and plays `source` end-to-end with audio, using only the
/// library API. Controls: `Space` play/pause, `Left`/`Right` seek -/+5s,
/// `Q`/`Esc` quit.
pub fn run_windowed(source: String) -> anyhow::Result<()> {
    println!("Windowed playback controls: Space = play/pause | Left/Right = seek -/+5s | Q/Esc = quit");
    let event_loop = EventLoop::<AppEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let mut app = WindowedApp::new(source, proxy, LatestFrameSlot::new());

    event_loop.run_app(&mut app)?;
    Ok(())
}
