use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    pub uuid: Uuid,
    pub created_at: OffsetDateTime,
}

impl Base {
    pub fn new() -> Self {
        Self {
            uuid: Uuid::now_v7(),
            created_at: OffsetDateTime::now_utc(),
        }
    }
}

impl Default for Base {
    fn default() -> Self {
        Self::new()
    }
}

pub trait HasBase {
    fn base(&self) -> &Base;
}
