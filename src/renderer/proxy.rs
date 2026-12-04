use std::sync::{Arc, Mutex};

use crate::{
    error::Result,
    renderer::{RenderFrame, VideoRenderer},
};

/// Frame slot holding only the most recent frame pushed by the pipeline.
///
/// Cloning shares the same storage; [`LatestFrameSlot::take`] removes and
/// returns the pending frame. Because the pipeline only keeps the newest frame,
/// a slow presenter drops intermediate frames instead of falling behind.
#[derive(Clone, Default)]
pub struct LatestFrameSlot {
    inner: Arc<Mutex<Option<RenderFrame>>>,
}

impl LatestFrameSlot {
    /// Creates an empty slot.
    pub fn new() -> Self {
        Self::default()
    }

    /// Removes and returns the newest pending frame, if any.
    pub fn take(&self) -> Option<RenderFrame> {
        match self.inner.lock() {
            Ok(mut slot) => slot.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }
}

/// [`VideoRenderer`] that stores the newest frame and invokes a wake callback
/// on every push.
///
/// Pair with [`LatestFrameSlot`]: the renderer goes into
/// [`crate::engine::EngineBuilder::with_renderer`], the slot is polled (usually
/// from a winit redraw handler) by the application's own presenter.
pub struct LatestFrameRenderer {
    slot: LatestFrameSlot,
    wake: Box<dyn Fn() + Send + Sync>,
}

impl LatestFrameRenderer {
    /// Creates a renderer whose `wake` closure runs after every frame push.
    /// Typical winit usage: `|_| window.request_redraw()` or an
    /// `EventLoopProxy::send_event`.
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> (Self, LatestFrameSlot) {
        let slot = LatestFrameSlot::new();
        (Self::with_slot(slot.clone(), wake), slot)
    }

    /// Creates a renderer bound to an existing [`LatestFrameSlot`], e.g. when
    /// the consumer already holds the slot and may recreate the renderer
    /// (fallback paths) without changing where frames are read.
    pub fn with_slot(slot: LatestFrameSlot, wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            slot,
            wake: Box::new(wake),
        }
    }
}

impl VideoRenderer for LatestFrameRenderer {
    fn upload_frame(&mut self, frame: RenderFrame) -> Result<()> {
        match self.slot.inner.lock() {
            Ok(mut pending) => *pending = Some(frame),
            Err(poisoned) => *poisoned.into_inner() = Some(frame),
        }

        (self.wake)();
        Ok(())
    }

    fn draw(&mut self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use crate::{
        core::{Base, ColorRange, ColorSpace, ColorTransfer, MediaTime, VideoPixelFormat},
        decoder::{VideoPlane, VideoPlanes},
        renderer::VideoRenderer,
    };

    use super::LatestFrameRenderer;

    fn sample_frame() -> crate::renderer::RenderFrame {
        crate::renderer::RenderFrame {
            base: Base::new(),
            pts: MediaTime::ZERO,
            duration: None,
            width: 4,
            height: 4,
            pixel_format: VideoPixelFormat::Yuv420p,
            color_space: ColorSpace::Bt709,
            color_range: ColorRange::Limited,
            color_transfer: ColorTransfer::Sdr,
            hdr_metadata: None,
            sample_aspect_ratio: (1, 1),
            planes: VideoPlanes::Yuv420p {
                y: VideoPlane::from_bytes(vec![0; 16], 4),
                u: VideoPlane::from_bytes(vec![128; 4], 2),
                v: VideoPlane::from_bytes(vec![128; 4], 2),
            },
        }
    }

    #[test]
    fn renderer_keeps_only_latest_frame_and_wakes() {
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = wakes.clone();
        let (mut renderer, slot) = LatestFrameRenderer::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });

        assert!(slot.take().is_none());

        renderer
            .upload_frame(sample_frame())
            .expect("first push should succeed");
        renderer
            .upload_frame(sample_frame())
            .expect("second push should succeed");

        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        let taken = slot.take().expect("latest frame should be stored");
        assert_eq!(taken.pts, MediaTime::ZERO);
        assert!(slot.take().is_none());
    }
}
