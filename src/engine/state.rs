use crate::{
    core::MediaTime,
    demuxer::MediaSource,
    error::{EngineError, Result},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackState {
    Idle,
    Loading,
    Playing,
    Paused,
    Seeking,
}

impl PlaybackState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Loading => "Loading",
            Self::Playing => "Playing",
            Self::Paused => "Paused",
            Self::Seeking => "Seeking",
        }
    }

    pub fn transition(self, command: &EngineCommand) -> Result<Self> {
        if matches!(command, EngineCommand::Load { .. }) {
            return Ok(Self::Loading);
        }

        if matches!(command, EngineCommand::Shutdown) {
            return Ok(self);
        }

        let next = match (self, command) {
            (Self::Idle, EngineCommand::Stop) => Self::Idle,

            (Self::Loading, EngineCommand::Play) => Self::Playing,
            (Self::Loading, EngineCommand::Stop) => Self::Idle,

            (Self::Playing, EngineCommand::Play) => Self::Playing,
            (Self::Playing, EngineCommand::Pause) => Self::Paused,
            (Self::Playing, EngineCommand::Seek { .. }) => Self::Seeking,
            (Self::Playing, EngineCommand::Stop) => Self::Idle,

            (Self::Paused, EngineCommand::Pause) => Self::Paused,
            (Self::Paused, EngineCommand::Play) => Self::Playing,
            (Self::Paused, EngineCommand::Seek { .. }) => Self::Seeking,
            (Self::Paused, EngineCommand::Stop) => Self::Idle,

            (Self::Seeking, EngineCommand::Seek { .. }) => Self::Seeking,
            (Self::Seeking, EngineCommand::Play) => Self::Playing,
            (Self::Seeking, EngineCommand::Pause) => Self::Paused,
            (Self::Seeking, EngineCommand::Stop) => Self::Idle,

            _ => {
                return Err(EngineError::InvalidStateTransition {
                    from: self.as_str(),
                    command: command.name(),
                });
            }
        };

        Ok(next)
    }
}

#[derive(Debug, Clone)]
pub enum EngineCommand {
    Load { source: MediaSource },
    Play,
    Pause,
    Seek { target: MediaTime },
    Stop,
    Shutdown,
}

impl EngineCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Load { .. } => "Load",
            Self::Play => "Play",
            Self::Pause => "Pause",
            Self::Seek { .. } => "Seek",
            Self::Stop => "Stop",
            Self::Shutdown => "Shutdown",
        }
    }
}
