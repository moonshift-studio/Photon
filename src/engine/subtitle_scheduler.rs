//! Display-time subtitle scheduling.
//!
//! Subtitle decoders emit cues as soon as they decode, which can be seconds
//! (or minutes) before the cue's display window opens. This module holds a
//! decoded-cue buffer and publishes [`PlaybackEvent::SubtitleCue`] /
//! [`PlaybackEvent::SubtitleCleared`] against the master clock so consumers
//! observe cues exactly while they are displayable — including after seeks
//! land inside (or outside) a cue's window.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use crossbeam_channel::{Receiver, Sender, never, select};

use crate::{
    clock::MasterClock,
    decoder::DecodedSubtitleCue,
    events::{PlaybackEvent, SubtitleCue},
};

/// Longest idle sleep between sync passes. The scheduler normally wakes
/// exactly when the next cue boundary is crossed; the cap bounds how stale a
/// transition can get when the playback rate changes or the clock drifts.
const MAX_SYNC_INTERVAL: Duration = Duration::from_millis(250);
/// Wake slightly before a cue boundary so transitions are not visually late.
const BOUNDARY_EARLY_WAKE: i64 = 2_000; // microseconds
/// Shortest sleep between sync passes when a boundary is imminent.
const MIN_SYNC_INTERVAL: Duration = Duration::from_millis(1);

/// Control messages for the subtitle scheduler worker.
pub(crate) enum SchedulerControl {
    /// The loaded source changed; drop every retained cue and only accept
    /// cues tagged with the new source from now on.
    SetSource { source_uri: Arc<str> },
    /// The playback position jumped; re-derive the displayable cue set.
    Seek { position_micros: i64 },
    Shutdown,
}

/// Shared slot mirroring the cue that is displayable at the playback
/// position, read by [`crate::engine::EngineRuntime::active_subtitle`].
pub(crate) type ActiveSubtitleSlot = Arc<Mutex<Option<SubtitleCue>>>;

/// One display-state transition the scheduler applied.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SubtitleTransition {
    /// A cue became displayable (or replaced the previous displayable set).
    Shown(SubtitleCue),
    /// No cue is displayable anymore.
    Cleared,
}

/// A retained decoded cue, tagged with its insertion order so repeated syncs
/// can compare cue identity without hashing payload bytes.
#[derive(Debug, Clone)]
struct ScheduledCue {
    id: u64,
    cue: SubtitleCue,
    /// Memory footprint for retention accounting.
    bytes: usize,
}

/// Pure subtitle scheduling state: retains decoded cues for the loaded
/// source and computes the displayable set for a playback position.
///
/// Retention: cues that already ended are kept for backward seeks and
/// evicted oldest-first while the retained set exceeds the byte budget.
/// Cues whose window is still open or upcoming are never evicted.
#[derive(Debug)]
pub(crate) struct SubtitleScheduler {
    source_uri: Option<Arc<str>>,
    cues: VecDeque<ScheduledCue>,
    visible: Vec<u64>,
    next_cue_id: u64,
    retained_bytes: usize,
    history_budget_bytes: usize,
    /// Newest position seen by a sync; only cues that ended before it are
    /// eligible for budget eviction.
    newest_position_micros: i64,
}

impl SubtitleScheduler {
    pub(crate) fn new(history_budget_bytes: usize) -> Self {
        Self {
            source_uri: None,
            cues: VecDeque::new(),
            visible: Vec::new(),
            next_cue_id: 0,
            retained_bytes: 0,
            history_budget_bytes: history_budget_bytes.max(1),
            newest_position_micros: i64::MIN,
        }
    }

    /// Number of retained cues (expired cues included, bounded by budget).
    #[cfg(test)]
    pub(crate) fn retained_cue_count(&self) -> usize {
        self.cues.len()
    }

    /// Replaces the loaded source, dropping every retained cue.
    pub(crate) fn set_source(&mut self, source_uri: Arc<str>) {
        if self
            .source_uri
            .as_ref()
            .is_some_and(|current| *current == source_uri)
        {
            return;
        }
        self.source_uri = Some(source_uri);
        self.cues.clear();
        self.visible.clear();
        self.retained_bytes = 0;
    }

    /// Adds a decoded cue. Cues tagged with a stale source are dropped;
    /// duplicates (a reloaded source re-decoding the same packet) collapse
    /// into the retained entry.
    pub(crate) fn insert(&mut self, decoded: DecodedSubtitleCue) {
        let DecodedSubtitleCue {
            source_uri: cue_source,
            cue,
        } = decoded;

        if self
            .source_uri
            .as_ref()
            .is_some_and(|source| *source != cue_source)
        {
            return;
        }

        let bytes = cue.text.len() + cue.bitmap.as_ref().map_or(0, |b| b.rgba.len());
        let duplicate = self.cues.iter().any(|existing| {
            existing.cue.start_micros == cue.start_micros
                && existing.cue.end_micros == cue.end_micros
                && existing.cue.text == cue.text
                && existing.bytes == bytes
        });
        if duplicate {
            return;
        }

        self.cues.push_back(ScheduledCue {
            id: self.next_cue_id,
            bytes,
            cue,
        });
        self.next_cue_id = self.next_cue_id.wrapping_add(1);

        // Keep the retained set ordered by display time (cue packets almost
        // always arrive in order; this only fixes up stragglers).
        sort_retained(&mut self.cues);
        self.evict_expired();
    }

    /// Re-derives the displayable cue set at `position`.
    pub(crate) fn sync(&mut self, position_micros: i64) -> Vec<SubtitleTransition> {
        let now_visible = self.displayable(position_micros);
        self.transition_to(now_visible, position_micros)
    }

    /// Re-derives the displayable cue set after a position jump.
    ///
    /// Unlike [`Self::sync`], a cue active at the new position is re-emitted
    /// even when it was already displayed (its display context changed), and
    /// a `Cleared` transition is produced whenever the new position sits
    /// outside every cue.
    pub(crate) fn seek(&mut self, position_micros: i64) -> Vec<SubtitleTransition> {
        let now_visible = self.displayable(position_micros);
        let mut transitions = Vec::new();

        if !self.visible.is_empty() && now_visible.is_empty() {
            transitions.push(SubtitleTransition::Cleared);
        }
        for scheduled in &now_visible {
            transitions.push(SubtitleTransition::Shown(scheduled.cue.clone()));
        }

        self.visible = now_visible.iter().map(|scheduled| scheduled.id).collect();
        self.newest_position_micros = self.newest_position_micros.max(position_micros);
        self.evict_expired();
        transitions
    }

    /// Timestamp of the next cue boundary (a future cue start, or the end of
    /// a currently displayed cue), for wake scheduling.
    pub(crate) fn next_boundary(&self, position_micros: i64) -> Option<i64> {
        let mut boundary: Option<i64> = None;
        for scheduled in &self.cues {
            let start = scheduled.cue.start_micros;
            let end = scheduled.cue.end_micros;
            if start > position_micros {
                boundary = Some(boundary.map_or(start, |current: i64| current.min(start)));
            }
            if self.visible.contains(&scheduled.id) && end > position_micros {
                boundary = Some(boundary.map_or(end, |current: i64| current.min(end)));
            }
        }
        boundary
    }

    fn displayable(&self, position_micros: i64) -> Vec<ScheduledCue> {
        self.cues
            .iter()
            .filter(|scheduled| {
                scheduled.cue.start_micros <= position_micros
                    && position_micros < scheduled.cue.end_micros
            })
            .cloned()
            .collect()
    }

    fn transition_to(
        &mut self,
        now_visible: Vec<ScheduledCue>,
        position_micros: i64,
    ) -> Vec<SubtitleTransition> {
        let mut transitions = Vec::new();

        for scheduled in &now_visible {
            if !self.visible.contains(&scheduled.id) {
                transitions.push(SubtitleTransition::Shown(scheduled.cue.clone()));
            }
        }
        if !self.visible.is_empty() && now_visible.is_empty() {
            transitions.push(SubtitleTransition::Cleared);
        }

        self.visible = now_visible.iter().map(|scheduled| scheduled.id).collect();
        // The eviction watermark only ever moves forward: a backward sync at
        // a position before retained cues must not make them evictable.
        self.newest_position_micros = self.newest_position_micros.max(position_micros);
        self.evict_expired();
        transitions
    }

    /// Drops cues that ended before the newest observed position while the
    /// retained set exceeds the byte budget, oldest first. Cues whose window
    /// is still open or upcoming are never evicted.
    fn evict_expired(&mut self) {
        self.retained_bytes = self.cues.iter().map(|scheduled| scheduled.bytes).sum();
        while self.retained_bytes > self.history_budget_bytes {
            let Some(front) = self.cues.front() else {
                break;
            };
            if front.cue.end_micros > self.newest_position_micros {
                break;
            }
            if let Some(removed) = self.cues.pop_front() {
                self.retained_bytes = self.retained_bytes.saturating_sub(removed.bytes);
            }
        }
    }
}

/// Restores `cues` to display-time order. Cues almost always arrive in
/// order, so a sorted run is detected without copying.
fn sort_retained(cues: &mut VecDeque<ScheduledCue>) {
    let (front, back) = cues.as_slices();
    if back.is_empty()
        && front
            .windows(2)
            .all(|window| window[0].cue.start_micros <= window[1].cue.start_micros)
    {
        return;
    }
    let mut sorted = Vec::from(cues.make_contiguous());
    sorted.sort_by_key(|scheduled: &ScheduledCue| {
        (
            scheduled.cue.start_micros,
            scheduled.cue.end_micros,
            scheduled.id,
        )
    });
    *cues = sorted.into();
}

/// Worker loop: drains decoded cues, syncs against the playback clock, and
/// publishes display-time events.
///
/// The active-subtitle slot is updated on every transition so
/// [`crate::engine::EngineRuntime::active_subtitle`] can serve the latest
/// displayable cue without racing the event channel.
pub(crate) fn run_subtitle_scheduler(
    cue_rx: Receiver<DecodedSubtitleCue>,
    control_rx: Receiver<SchedulerControl>,
    clock: Arc<MasterClock>,
    active_slot: ActiveSubtitleSlot,
    event_tx: Sender<PlaybackEvent>,
    history_budget_bytes: usize,
) -> crate::error::Result<()> {
    let mut scheduler = SubtitleScheduler::new(history_budget_bytes);
    // When the subtitle decoder exits, this becomes None so the select stops
    // waiting on a permanently-ready disconnected channel.
    let mut cue_rx_open = Some(&cue_rx);

    loop {
        let position_micros = clock.current_pts().as_micros();
        let timeout = wake_timeout(&scheduler, position_micros);

        select! {
            recv(control_rx) -> message => match message {
                Ok(SchedulerControl::SetSource { source_uri }) => {
                    scheduler.set_source(source_uri);
                    if let Ok(mut slot) = active_slot.lock() {
                        *slot = None;
                    }
                }
                Ok(SchedulerControl::Seek { position_micros }) => {
                    let transitions = scheduler.seek(position_micros);
                    apply_transitions(&active_slot, &event_tx, &transitions);
                }
                Ok(SchedulerControl::Shutdown) | Err(_) => return Ok(()),
            },
            recv(cue_rx_open.unwrap_or(&never())) -> message => match message {
                Ok(decoded) => {
                    scheduler.insert(decoded);
                    let position = clock.current_pts().as_micros();
                    let transitions = scheduler.sync(position);
                    apply_transitions(&active_slot, &event_tx, &transitions);
                }
                // The subtitle decoder exited; keep servicing control
                // messages until the runtime shuts down.
                Err(_) => cue_rx_open = None,
            },
            default(timeout) => {
                let position = clock.current_pts().as_micros();
                let transitions = scheduler.sync(position);
                apply_transitions(&active_slot, &event_tx, &transitions);
            }
        }
    }
}

/// Mirrors each transition into the shared slot and the event channel.
fn apply_transitions(
    active_slot: &ActiveSubtitleSlot,
    event_tx: &Sender<PlaybackEvent>,
    transitions: &[SubtitleTransition],
) {
    for transition in transitions {
        match transition {
            SubtitleTransition::Shown(cue) => {
                if let Ok(mut slot) = active_slot.lock() {
                    *slot = Some(cue.clone());
                }
                let _ = event_tx.send(PlaybackEvent::SubtitleCue(cue.clone()));
            }
            SubtitleTransition::Cleared => {
                if let Ok(mut slot) = active_slot.lock() {
                    *slot = None;
                }
                let _ = event_tx.send(PlaybackEvent::SubtitleCleared);
            }
        }
    }
}

/// Sleep until the next cue boundary (minus a small early-wake margin), or
/// the idle cap when no cue is pending.
fn wake_timeout(scheduler: &SubtitleScheduler, position_micros: i64) -> Duration {
    let Some(boundary) = scheduler.next_boundary(position_micros) else {
        return MAX_SYNC_INTERVAL;
    };

    let until_boundary = boundary
        .saturating_sub(BOUNDARY_EARLY_WAKE)
        .saturating_sub(position_micros)
        .max(0);
    Duration::from_micros(until_boundary as u64).max(MIN_SYNC_INTERVAL)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{SubtitleScheduler, SubtitleTransition};
    use crate::{decoder::DecodedSubtitleCue, events::SubtitleBitmap, events::SubtitleCue};

    fn source() -> Arc<str> {
        Arc::from("sample.mp4")
    }

    fn text_cue(start_micros: i64, end_micros: i64, text: &str) -> DecodedSubtitleCue {
        DecodedSubtitleCue {
            source_uri: source(),
            cue: SubtitleCue::text(start_micros, end_micros, text),
        }
    }

    fn text_cue_from(
        source_uri: &str,
        start_micros: i64,
        end_micros: i64,
        text: &str,
    ) -> DecodedSubtitleCue {
        DecodedSubtitleCue {
            source_uri: Arc::from(source_uri),
            cue: SubtitleCue::text(start_micros, end_micros, text),
        }
    }

    fn bitmap_cue(start_micros: i64, end_micros: i64, pixels: usize) -> DecodedSubtitleCue {
        DecodedSubtitleCue {
            source_uri: source(),
            cue: SubtitleCue::bitmap(
                start_micros,
                end_micros,
                SubtitleBitmap {
                    rgba: Arc::from(vec![0u8; pixels * 4].into_boxed_slice()),
                    width: 1,
                    height: pixels as u32,
                    x: 0,
                    y: 0,
                },
            ),
        }
    }

    fn shown(transitions: &[SubtitleTransition]) -> Vec<&SubtitleCue> {
        transitions
            .iter()
            .filter_map(|transition| match transition {
                SubtitleTransition::Shown(cue) => Some(cue),
                SubtitleTransition::Cleared => None,
            })
            .collect()
    }

    #[test]
    fn cues_are_emitted_inside_their_window_only() {
        let mut scheduler = SubtitleScheduler::new(1024);
        scheduler.set_source(source());
        scheduler.insert(text_cue(1_000_000, 2_000_000, "hello"));

        assert!(shown(&scheduler.sync(500_000)).is_empty());
        assert_eq!(
            shown(&scheduler.sync(1_000_000)),
            [&SubtitleCue::text(1_000_000, 2_000_000, "hello")]
        );
        // Still displayed: no new transition.
        assert!(shown(&scheduler.sync(1_500_000)).is_empty());
        // Window ends: cleared.
        assert_eq!(
            scheduler.sync(2_000_000),
            vec![SubtitleTransition::Cleared]
        );
    }

    #[test]
    fn seek_restarts_the_displayable_set() {
        let mut scheduler = SubtitleScheduler::new(1024);
        scheduler.set_source(source());
        scheduler.insert(text_cue(0, 2_000_000, "straddles"));
        assert_eq!(
            shown(&scheduler.sync(0)),
            [&SubtitleCue::text(0, 2_000_000, "straddles")]
        );

        // Seek forward past the cue: cleared.
        assert_eq!(
            scheduler.seek(3_000_000),
            vec![SubtitleTransition::Cleared]
        );

        // Seek backward into the cue's window: re-shown (retained).
        assert_eq!(
            shown(&scheduler.seek(1_000_000)),
            [&SubtitleCue::text(0, 2_000_000, "straddles")]
        );
    }

    #[test]
    fn stale_source_cues_are_dropped() {
        let mut scheduler = SubtitleScheduler::new(1024);
        scheduler.set_source(Arc::from("first.mp4"));
        scheduler.insert(text_cue_from("first.mp4", 0, 1_000_000, "from first"));

        scheduler.set_source(Arc::from("second.mp4"));
        assert_eq!(scheduler.retained_cue_count(), 0);

        // A cue still in flight from the previous source must be dropped.
        scheduler.insert(text_cue_from("first.mp4", 0, 1_000_000, "from first again"));
        assert_eq!(scheduler.retained_cue_count(), 0);
        assert!(shown(&scheduler.sync(0)).is_empty());

        scheduler.insert(text_cue_from("second.mp4", 0, 1_000_000, "from second"));
        assert_eq!(scheduler.retained_cue_count(), 1);
    }

    #[test]
    fn duplicate_cues_collapse() {
        let mut scheduler = SubtitleScheduler::new(1024);
        scheduler.set_source(source());
        scheduler.insert(text_cue(0, 1_000_000, "same"));
        scheduler.insert(text_cue(0, 1_000_000, "same"));
        assert_eq!(scheduler.retained_cue_count(), 1);
        assert_eq!(shown(&scheduler.sync(0)).len(), 1);
    }

    #[test]
    fn budget_eviction_drops_oldest_expired_cues() {
        let mut scheduler = SubtitleScheduler::new(1_000);
        scheduler.set_source(source());

        // 1000 bytes of text each.
        let text = "x".repeat(1_000);
        scheduler.insert(text_cue(0, 100, &text));
        scheduler.insert(text_cue(100, 200, &text));
        scheduler.insert(text_cue(200, 300, &text));
        scheduler.sync(0);
        assert_eq!(scheduler.retained_cue_count(), 3);

        // At 250ms the first two cues have expired and the budget (one cue)
        // evicts them oldest-first; the displayed third one is untouched.
        scheduler.sync(250);
        assert_eq!(scheduler.retained_cue_count(), 1);
    }

    #[test]
    fn upcoming_and_active_cues_are_never_evicted() {
        let mut scheduler = SubtitleScheduler::new(1);
        scheduler.set_source(source());

        let text = "y".repeat(2_000);
        scheduler.insert(text_cue(10_000_000, 20_000_000, &text));
        scheduler.sync(0);
        assert_eq!(scheduler.retained_cue_count(), 1);
        assert_eq!(
            scheduler.next_boundary(0),
            Some(10_000_000)
        );
    }

    #[test]
    fn bitmap_payloads_are_retained_within_budget() {
        let mut scheduler = SubtitleScheduler::new(8_192);
        scheduler.set_source(source());

        for index in 0..4 {
            scheduler.insert(bitmap_cue(
                index * 1_000_000,
                (index + 1) * 1_000_000,
                512,
            ));
        }
        scheduler.sync(0);
        // Expired ones evicted first while the budget holds; nothing newer
        // than the position may ever be dropped.
        assert!(scheduler.retained_cue_count() >= 1);
        assert!(scheduler.retained_cue_count() <= 4);
    }
}
