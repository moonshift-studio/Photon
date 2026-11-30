use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MediaTime(i64);

impl MediaTime {
    pub const ZERO: Self = Self(0);

    pub fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    pub fn from_millis(millis: i64) -> Self {
        Self(millis.saturating_mul(1_000))
    }

    pub fn from_duration(duration: Duration) -> Self {
        let micros = duration.as_micros().min(i64::MAX as u128) as i64;
        Self(micros)
    }

    pub fn as_micros(self) -> i64 {
        self.0
    }

    pub fn as_duration(self) -> Option<Duration> {
        if self.0 < 0 {
            return None;
        }
        Some(Duration::from_micros(self.0 as u64))
    }

    pub fn saturating_add_micros(self, delta_micros: i64) -> Self {
        Self(self.0.saturating_add(delta_micros))
    }
}
