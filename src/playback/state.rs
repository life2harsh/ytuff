use crate::core::Core;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::{Duration, Instant};

pub(crate) const AUTOPLAY_REFILL_THRESHOLD: usize = 4;
pub(crate) const PLAYBACK_FINISH_DEBOUNCE: Duration = Duration::from_millis(500);
pub(crate) const OUTPUT_DEVICE_MISSING_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionKind {
    Playlist,
    Album,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepeatMode {
    Off,
    All,
    One,
}

impl RepeatMode {
    pub(crate) fn cycle(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "repeat off",
            Self::All => "repeat all",
            Self::One => "repeat one",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ActiveCollection {
    all_ids: Vec<String>,
    kind: CollectionKind,
    cycle_scope: Vec<String>,
    cycle_order: Vec<String>,
}

impl ActiveCollection {
    pub(crate) fn new(
        ids: Vec<String>,
        start_index: usize,
        kind: CollectionKind,
        shuffle: bool,
    ) -> Option<Self> {
        if ids.is_empty() || start_index >= ids.len() {
            return None;
        }
        let cycle_scope = ids[start_index..].to_vec();
        let cycle_order = collection_order_from_scope(&cycle_scope, shuffle);
        Some(Self {
            all_ids: ids,
            kind,
            cycle_scope,
            cycle_order,
        })
    }

    pub(crate) fn contains(&self, id: &str) -> bool {
        self.cycle_order.iter().any(|candidate| candidate == id)
    }

    pub(crate) fn is_playlist(&self) -> bool {
        self.kind == CollectionKind::Playlist
    }

    pub(crate) fn current_id(&self) -> Option<&str> {
        self.cycle_order.first().map(String::as_str)
    }

    pub(crate) fn set_current(&mut self, current_id: &str) -> bool {
        let Some(pos) = self.cycle_order.iter().position(|c| c == current_id) else {
            return false;
        };
        if pos > 0 {
            self.cycle_order = self.cycle_order[pos..].to_vec();
        }
        if self.cycle_scope.first().map(String::as_str) != Some(current_id) {
            let mut next = vec![current_id.to_string()];
            next.extend(
                self.cycle_scope
                    .iter()
                    .skip(1)
                    .filter(|c| c.as_str() != current_id)
                    .cloned(),
            );
            self.cycle_scope = next;
        }
        true
    }

    pub(crate) fn rebuild_order(&mut self, shuffle: bool) {
        self.cycle_order = collection_order_from_scope(&self.cycle_scope, shuffle);
    }

    pub(crate) fn restart_cycle(&mut self, shuffle: bool) {
        self.cycle_scope = self.all_ids.clone();
        self.rebuild_order(shuffle);
    }
}

fn collection_order_from_scope(scope: &[String], shuffle: bool) -> Vec<String> {
    let Some((current, rest)) = scope.split_first() else {
        return Vec::new();
    };
    let mut order = vec![current.clone()];
    let mut remaining = rest.to_vec();
    if shuffle && remaining.len() > 1 {
        remaining.shuffle(&mut rand::thread_rng());
    }
    order.extend(remaining);
    order
}

pub(crate) fn sync_collection_queue(core: &Core, collection: &ActiveCollection, extras: &[String]) {
    let mut queue = collection
        .cycle_order
        .iter()
        .skip(1)
        .cloned()
        .collect::<Vec<_>>();
    queue.extend(extras.iter().cloned());
    core.set_queue(queue);
}

pub(crate) fn shuffle_queue(core: &Core) -> bool {
    let mut ids = core.q_ids();
    if ids.len() < 2 {
        return false;
    }
    ids.shuffle(&mut rand::thread_rng());
    core.set_queue(ids);
    true
}

pub(crate) fn non_collection_queue_ids(core: &Core, collection: &ActiveCollection) -> Vec<String> {
    let collection_ids: HashSet<&str> = collection.all_ids.iter().map(String::as_str).collect();
    core.q_ids()
        .into_iter()
        .filter(|id| !collection_ids.contains(id.as_str()))
        .collect()
}

pub(crate) fn playback_completion_confirmed(
    sink_empty: bool,
    current_pos: u64,
    current_duration: u64,
    empty_since: &mut Option<Instant>,
    now: Instant,
) -> bool {
    if !sink_empty {
        *empty_since = None;
        return false;
    }
    let first_empty_at = *empty_since.get_or_insert(now);
    let near_track_end = current_duration > 0 && current_pos.saturating_add(1) >= current_duration;
    near_track_end || now.duration_since(first_empty_at) >= PLAYBACK_FINISH_DEBOUNCE
}

pub(crate) fn output_recovery_needed(
    has_stream_handle: bool,
    current_device_name: Option<&str>,
    available_devices: &[String],
    device_missing_since: &mut Option<Instant>,
    now: Instant,
) -> bool {
    let Some(name) = current_device_name.filter(|_| has_stream_handle) else {
        *device_missing_since = None;
        return true;
    };
    if available_devices.iter().any(|device| device == name) {
        *device_missing_since = None;
        return false;
    }
    let first_missing_at = *device_missing_since.get_or_insert(now);
    now.duration_since(first_missing_at) >= OUTPUT_DEVICE_MISSING_GRACE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_completion_waits_for_debounce_when_not_near_track_end() {
        let now = Instant::now();
        let mut empty_since = None;

        assert!(!playback_completion_confirmed(
            true,
            12,
            120,
            &mut empty_since,
            now,
        ));
        assert!(!playback_completion_confirmed(
            true,
            12,
            120,
            &mut empty_since,
            now + PLAYBACK_FINISH_DEBOUNCE - Duration::from_millis(1),
        ));
        assert!(playback_completion_confirmed(
            true,
            12,
            120,
            &mut empty_since,
            now + PLAYBACK_FINISH_DEBOUNCE,
        ));
    }

    #[test]
    fn playback_completion_finishes_immediately_near_known_end() {
        let now = Instant::now();
        let mut empty_since = None;

        assert!(playback_completion_confirmed(
            true,
            119,
            120,
            &mut empty_since,
            now,
        ));
    }

    #[test]
    fn output_recovery_waits_for_sustained_device_loss() {
        let now = Instant::now();
        let mut missing_since = None;
        let devices = vec!["Speakers".to_string()];

        assert!(!output_recovery_needed(
            true,
            Some("Headphones"),
            &devices,
            &mut missing_since,
            now,
        ));
        assert!(!output_recovery_needed(
            true,
            Some("Headphones"),
            &devices,
            &mut missing_since,
            now + OUTPUT_DEVICE_MISSING_GRACE - Duration::from_millis(1),
        ));
        assert!(output_recovery_needed(
            true,
            Some("Headphones"),
            &devices,
            &mut missing_since,
            now + OUTPUT_DEVICE_MISSING_GRACE,
        ));
    }
}
