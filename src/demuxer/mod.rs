use std::{sync::Arc, time::Duration};

use crossbeam_channel::{Receiver, Sender};

#[cfg(feature = "ffmpeg")]
mod ffmpeg_backend;

use crate::{
    error::{EngineError, Result},
    events::EventSink,
};

#[cfg(feature = "ffmpeg")]
pub use ffmpeg_backend::{FfmpegDemuxer, FfmpegDemuxerConfig};

#[derive(Debug, Clone)]
pub struct MediaSource {
    pub base: crate::core::Base,
    pub uri: String,
}

impl MediaSource {
    pub fn new(uri: impl Into<String>) -> Self {
        Self {
            base: crate::core::Base::new(),
            uri: uri.into(),
        }
    }
}

impl crate::core::HasBase for MediaSource {
    fn base(&self) -> &crate::core::Base {
        &self.base
    }
}

#[derive(Debug, Clone)]
pub struct DemuxedPacket {
    pub base: crate::core::Base,
    pub source_uri: Arc<str>,
    pub stream_kind: crate::core::StreamKind,
    pub stream_index: usize,
    pub pts: Option<crate::core::MediaTime>,
    pub dts: Option<crate::core::MediaTime>,
    pub duration: Option<Duration>,
    pub payload: Vec<u8>,
}

impl crate::core::HasBase for DemuxedPacket {
    fn base(&self) -> &crate::core::Base {
        &self.base
    }
}

pub trait PacketSink: Send + Sync {
    fn push_packet(&self, packet: DemuxedPacket) -> Result<()>;
}

#[derive(Debug, Clone)]
pub enum DemuxControl {
    Load { source: MediaSource },
    Play,
    Pause,
    Seek { target: crate::core::MediaTime },
    Stop,
    Shutdown,
}

/// Worker that reads a media source into [`DemuxedPacket`]s.
///
/// `event_sink` receives load results (including
/// [`crate::events::PlaybackEvent::LoadFailed`]), probed source metadata, and
/// end-of-stream notifications.
pub trait DemuxerWorker: Send + 'static {
    fn run(
        self: Box<Self>,
        control_rx: Receiver<DemuxControl>,
        packet_tx: Sender<DemuxedPacket>,
        event_sink: EventSink,
    ) -> Result<()>;
}

#[derive(Debug, Default)]
pub struct NoopDemuxer;

impl DemuxerWorker for NoopDemuxer {
    fn run(
        self: Box<Self>,
        control_rx: Receiver<DemuxControl>,
        _packet_tx: Sender<DemuxedPacket>,
        _event_sink: EventSink,
    ) -> Result<()> {
        loop {
            match control_rx.recv() {
                Ok(DemuxControl::Shutdown) => return Ok(()),
                Ok(_) => {}
                Err(_) => {
                    return Err(EngineError::ChannelDisconnected {
                        channel: "demux control channel",
                    });
                }
            }
        }
    }
}
