mod builder;
mod runtime;
mod state;

use std::{sync::Arc, time::Duration};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError, bounded};

use crate::{
    clock::{FrameSyncAction, MasterClock},
    core::MediaTime,
    decoder::DecodedVideoFrame,
    error::{EngineError, Result},
    renderer::RenderFrame,
};

pub use builder::EngineBuilder;
pub use runtime::{EngineRuntime, PipelineBackends, PipelineStats, RuntimeConfig};
pub use state::{EngineCommand, PlaybackState};

#[derive(Debug, Clone)]
pub struct EngineIngress {
    pub command_tx: Sender<EngineCommand>,
    pub decoder_video_tx: Sender<DecodedVideoFrame>,
}

#[derive(Debug, Clone)]
pub struct RendererIngress {
    pub video_rx: Receiver<RenderFrame>,
}

#[derive(Debug)]
pub struct EngineChannels {
    pub command_rx: Receiver<EngineCommand>,
    pub decoded_video_rx: Receiver<DecodedVideoFrame>,
    pub renderer_video_tx: Sender<RenderFrame>,
}

pub fn build_pipeline_channels(
    command_capacity: usize,
    decoded_video_capacity: usize,
    renderer_capacity: usize,
) -> (EngineIngress, EngineChannels, RendererIngress) {
    let (command_tx, command_rx) = bounded(command_capacity);
    let (decoder_video_tx, decoded_video_rx) = bounded(decoded_video_capacity);
    let (renderer_video_tx, video_rx) = bounded(renderer_capacity);

    (
        EngineIngress {
            command_tx,
            decoder_video_tx,
        },
        EngineChannels {
            command_rx,
            decoded_video_rx,
            renderer_video_tx,
        },
        RendererIngress { video_rx },
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineTick {
    Idle,
    StateChanged {
        from: PlaybackState,
        to: PlaybackState,
    },
    FrameQueued {
        pts: MediaTime,
    },
    FrameDropped {
        pts: MediaTime,
        late_by: Duration,
    },
    Wait(Duration),
    ShutdownRequested,
}

pub struct PlaybackEngine {
    state: PlaybackState,
    shutdown_requested: bool,
    clock: Arc<MasterClock>,
    channels: EngineChannels,
    pending_video: Option<DecodedVideoFrame>,
}

impl PlaybackEngine {
    pub fn new(clock: Arc<MasterClock>, channels: EngineChannels) -> Self {
        Self {
            state: PlaybackState::Idle,
            shutdown_requested: false,
            clock,
            channels,
            pending_video: None,
        }
    }

    pub fn state(&self) -> PlaybackState {
        self.state
    }

    pub fn is_shutdown_requested(&self) -> bool {
        self.shutdown_requested
    }

    pub fn tick(&mut self, max_wait: Duration) -> Result<EngineTick> {
        if self.shutdown_requested {
            return Ok(EngineTick::ShutdownRequested);
        }

        if let Some(state_change) = self.drain_commands()? {
            if self.shutdown_requested {
                return Ok(EngineTick::ShutdownRequested);
            }
            return Ok(state_change);
        }

        if self.state != PlaybackState::Playing {
            return Ok(EngineTick::Idle);
        }

        self.drive_video_flow(max_wait)
    }

    fn drain_commands(&mut self) -> Result<Option<EngineTick>> {
        let mut state_change = None;

        loop {
            match self.channels.command_rx.try_recv() {
                Ok(command) => {
                    let from = self.state;
                    self.apply_command(command)?;
                    if from != self.state {
                        state_change = Some(EngineTick::StateChanged {
                            from,
                            to: self.state,
                        });
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    return Err(EngineError::ChannelDisconnected {
                        channel: "engine command channel",
                    });
                }
            }
        }

        Ok(state_change)
    }

    fn apply_command(&mut self, command: EngineCommand) -> Result<()> {
        if matches!(command, EngineCommand::Shutdown) {
            self.shutdown_requested = true;
            return Ok(());
        }

        let next_state = self.state.transition(&command)?;

        match command {
            EngineCommand::Load { source: _ } => {
                self.pending_video = None;
                self.clock.seek(MediaTime::ZERO);
                self.clock.pause();
            }
            EngineCommand::Play => self.clock.resume(),
            EngineCommand::Pause => self.clock.pause(),
            EngineCommand::Seek { target } => {
                self.pending_video = None;
                self.clock.seek(target);
            }
            EngineCommand::Stop => {
                self.pending_video = None;
                self.clock.pause();
                self.clock.seek(MediaTime::ZERO);
            }
            EngineCommand::Shutdown => {}
        }

        self.state = next_state;
        Ok(())
    }

    fn drive_video_flow(&mut self, max_wait: Duration) -> Result<EngineTick> {
        if self.pending_video.is_none() {
            match self.channels.decoded_video_rx.recv_timeout(max_wait) {
                Ok(frame) => self.pending_video = Some(frame),
                Err(RecvTimeoutError::Timeout) => return Ok(EngineTick::Wait(max_wait)),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(EngineError::ChannelDisconnected {
                        channel: "decoder -> engine video channel",
                    });
                }
            }
        }

        let Some(frame) = self.pending_video.take() else {
            return Ok(EngineTick::Idle);
        };

        let pts = frame.pts;
        match self.clock.classify_video_pts(pts) {
            FrameSyncAction::RenderNow => {
                self.channels
                    .renderer_video_tx
                    .send(frame.into())
                    .map_err(|_| EngineError::ChannelDisconnected {
                        channel: "engine -> renderer video channel",
                    })?;
                Ok(EngineTick::FrameQueued { pts })
            }
            FrameSyncAction::Wait(delay) => {
                self.pending_video = Some(frame);
                Ok(EngineTick::Wait(delay))
            }
            FrameSyncAction::DropLate { late_by } => Ok(EngineTick::FrameDropped { pts, late_by }),
        }
    }
}
