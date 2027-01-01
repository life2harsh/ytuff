use crate::core::Core;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::{Duration, Instant};

pub(crate) const AUTOPLAY_REFILL_THRESHOLD: usize = 4;
pub(crate) const PLAYBACK_FINISH_DEBOUNCE: Duration = Duration::from_millis(500);
pub(crate) const OUTPUT_DEVICE_MISSING_GRACE: Duration = Duration::from_secs(2);
pub(crate) const NO_OUTPUT_MSG: &str = "No audio output available; waiting for another device";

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

    pub(crate) fn restart_cycle(&mut self, shuffle: bool, core: &Core) {
        self.cycle_scope = live_ids(&self.all_ids, core);
        self.rebuild_order(shuffle);
    }
}

fn live_ids<'a>(ids: impl IntoIterator<Item = &'a String>, core: &Core) -> Vec<String> {
    ids.into_iter()
        .filter(|id| core.track(id).is_some())
        .cloned()
        .collect()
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

fn sync_collection_queue(core: &Core, collection: &ActiveCollection, extras: &[String]) {
    let mut queue = live_ids(collection.cycle_order.iter().skip(1), core);
    queue.extend(extras.iter().cloned());
    core.set_queue(queue);
}

fn shuffle_queue(core: &Core) -> bool {
    let mut ids = core.q_ids();
    if ids.len() < 2 {
        return false;
    }
    ids.shuffle(&mut rand::thread_rng());
    core.set_queue(ids);
    true
}

fn non_collection_queue_ids(core: &Core, collection: &ActiveCollection) -> Vec<String> {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingAdvance {
    Next,
    TrackFinished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrackStartMode {
    Direct,
    ClearQueue,
    InQueue,
}

#[derive(Debug, Clone)]
pub(crate) enum Event {
    PlayTrack(String, TrackStartMode),
    PlayCollection(Vec<String>, usize, CollectionKind),
    Prepared {
        id: String,
        offset: u64,
        paused: bool,
        preserve_on_error: bool,
        result: Result<u64, String>,
        now: Instant,
    },
    Pause(Instant),
    Resume(Instant),
    TogglePause(Instant),
    Stop,
    ClearQueue,
    Next,
    Prev(Instant),
    ToggleAutoplay,
    SetAutoplay(bool),
    ToggleRepeat,
    ToggleShuffle,
    Tick {
        now: Instant,
        sink_empty: bool,
        available_devices: Option<Vec<String>>,
        stream_alive: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Effect {
    Prepare {
        id: String,
        offset: u64,
        paused: bool,
        preserve_on_error: bool,
    },
    PlaySink,
    PauseSink,
    DropSink,
    RestoreSink(u64),
    RestartInPlace(Option<String>),
    SeedAutoplay {
        seed_id: String,
        sync: bool,
    },
    PrefetchNext,
    RecoverOutput {
        previous_device: Option<String>,
        saved_pos: u64,
        was_playing: bool,
    },
    RetryOutputRestore,
    UpdateDiscord(String),
    ClearDiscord,
    NotifyAutoplay(bool),
    NotifyRepeat(RepeatMode),
    NotifyShuffle(bool),
    Message(String),
}

pub(crate) struct PlayerState {
    pub(crate) active_collection: Option<ActiveCollection>,
    pub(crate) queue_before_shuffle: Option<Vec<String>>,
    pub(crate) current_file_path: Option<String>,
    pub(crate) current_duration: u64,
    pub(crate) elapsed_before_pause: u64,
    pub(crate) playback_start: Option<Instant>,
    pub(crate) is_paused: bool,
    pub(crate) last_finished_track_id: Option<String>,
    pub(crate) preparing_track_id: Option<String>,
    pub(crate) has_sink: bool,
    pub(crate) has_stream_handle: bool,
    pub(crate) current_device_name: Option<String>,
    pub(crate) waiting_for_output_recovery: bool,
    pub(crate) empty_sink_since: Option<Instant>,
    pub(crate) missing_device_since: Option<Instant>,
    pub(crate) autoplay: bool,
    pub(crate) repeat_mode: RepeatMode,
    pub(crate) shuffle_enabled: bool,
    pending_advance: Option<PendingAdvance>,
}

impl PlayerState {
    pub(crate) fn new(
        autoplay: bool,
        has_stream_handle: bool,
        current_device_name: Option<String>,
    ) -> Self {
        Self {
            active_collection: None,
            queue_before_shuffle: None,
            current_file_path: None,
            current_duration: 0,
            elapsed_before_pause: 0,
            playback_start: None,
            is_paused: false,
            last_finished_track_id: None,
            preparing_track_id: None,
            has_sink: false,
            has_stream_handle,
            current_device_name,
            waiting_for_output_recovery: !has_stream_handle,
            empty_sink_since: None,
            missing_device_since: None,
            autoplay,
            repeat_mode: RepeatMode::Off,
            shuffle_enabled: false,
            pending_advance: None,
        }
    }

    pub(crate) fn position_at(&self, now: Instant) -> u64 {
        let running = if self.has_sink && !self.is_paused {
            self.playback_start
                .map_or(0, |s| now.saturating_duration_since(s).as_secs())
        } else {
            0
        };
        let pos = self.elapsed_before_pause + running;
        if self.current_duration > 0 {
            pos.min(self.current_duration)
        } else {
            pos
        }
    }

    pub(crate) fn needs_polling(&self) -> bool {
        self.waiting_for_output_recovery || self.missing_device_since.is_some()
    }

    pub(crate) fn mark_output_unavailable(&mut self) {
        self.waiting_for_output_recovery = true;
    }

    pub(crate) fn defer_sink_seek(&mut self, new_pos: u64, resume: bool, core: &Core) {
        self.preparing_track_id = None;
        self.has_sink = false;
        self.elapsed_before_pause = new_pos;
        self.playback_start = None;
        if resume {
            self.is_paused = false;
        }
        if self.has_restore_target(core) {
            self.waiting_for_output_recovery = true;
        }
    }

    fn push_recover_output(
        &mut self,
        previous_device: Option<String>,
        now: Instant,
        core: &Core,
        effects: &mut Vec<Effect>,
    ) {
        self.missing_device_since = None;
        let (saved_pos, was_playing) = self.begin_output_rebuild(now, core);
        effects.push(Effect::RecoverOutput {
            previous_device,
            saved_pos,
            was_playing,
        });
    }

    pub(crate) fn sync_output_on_wake(
        &mut self,
        available_devices: &[String],
        stream_alive: bool,
        was_asleep: bool,
        now: Instant,
        core: &Core,
    ) -> Vec<Effect> {
        let mut effects = Vec::new();
        if !self.has_stream_handle || self.current_device_name.is_none() {
            if !available_devices.is_empty() {
                self.push_recover_output(None, now, core, &mut effects);
            }
            return effects;
        }
        let missing = output_recovery_needed(
            self.has_stream_handle,
            self.current_device_name.as_deref(),
            available_devices,
            &mut self.missing_device_since,
            now,
        );
        // Only skip the 2-second grace period when the loop was asleep (paused/stopped) or the
        // active stream is confirmed dead; a single transient listing failure while awake & alive
        // must respect OUTPUT_DEVICE_MISSING_GRACE.
        let skip_grace = !available_devices.is_empty()
            && ((was_asleep && self.missing_device_since.is_some()) || !stream_alive);
        if missing || skip_grace {
            let previous_device = self.current_device_name.clone();
            self.push_recover_output(previous_device, now, core, &mut effects);
        }
        effects
    }

    pub(crate) fn has_restore_target(&self, core: &Core) -> bool {
        core.cur_id().is_some() || self.current_file_path.is_some()
    }

    pub(crate) fn apply(&mut self, event: Event, core: &Core) -> Vec<Effect> {
        let mut effects = Vec::new();
        match event {
            Event::PlayTrack(id, mode) => self.handle_play_track(id, mode, core, &mut effects),
            Event::PlayCollection(ids, start, kind) => {
                self.handle_play_collection(ids, start, kind, core, &mut effects)
            }
            Event::Prepared {
                id,
                offset,
                paused,
                preserve_on_error,
                result,
                now,
            } => self.handle_prepared(
                id,
                offset,
                paused,
                preserve_on_error,
                result,
                now,
                core,
                &mut effects,
            ),
            Event::Pause(now) => self.handle_pause(now, core, &mut effects),
            Event::Resume(now) => self.handle_resume(now, core, &mut effects),
            Event::TogglePause(now) if self.is_paused => {
                self.handle_resume(now, core, &mut effects)
            }
            Event::TogglePause(now) => self.handle_pause(now, core, &mut effects),
            Event::Stop => self.handle_stop(core, &mut effects),
            Event::ClearQueue => {
                core.clear_queue();
                self.queue_before_shuffle = None;
                if self.active_collection.is_none() {
                    self.disable_shuffle(&mut effects);
                }
            }
            Event::Next => self.handle_next(core, &mut effects),
            Event::Prev(now) => self.handle_prev(now, core, &mut effects),
            Event::ToggleAutoplay => {
                self.autoplay = !self.autoplay;
                effects.push(Effect::NotifyAutoplay(self.autoplay));
                let state = if self.autoplay { "enabled" } else { "disabled" };
                effects.push(Effect::Message(format!("autoplay {state}")));
            }
            Event::SetAutoplay(enabled) => {
                self.autoplay = enabled;
                effects.push(Effect::NotifyAutoplay(enabled));
            }
            Event::ToggleRepeat => {
                self.repeat_mode = self.repeat_mode.cycle();
                effects.push(Effect::NotifyRepeat(self.repeat_mode));
                effects.push(Effect::Message(self.repeat_mode.label().to_string()));
            }
            Event::ToggleShuffle => self.handle_toggle_shuffle(core, &mut effects),
            Event::Tick {
                now,
                sink_empty,
                available_devices,
                stream_alive,
            } => self.handle_tick(
                now,
                sink_empty,
                available_devices,
                stream_alive,
                core,
                &mut effects,
            ),
        }
        effects
    }

    fn clear_active_sink(&mut self, effects: &mut Vec<Effect>) {
        self.has_sink = false;
        self.playback_start = None;
        self.empty_sink_since = None;
        effects.push(Effect::DropSink);
    }

    fn stop_finished_sink(&mut self, finished_id: Option<String>, effects: &mut Vec<Effect>) {
        if finished_id.is_none() {
            self.current_file_path = None;
        }
        self.last_finished_track_id = finished_id;
        self.clear_active_sink(effects);
    }

    pub(crate) fn complete_advance(&mut self, core: &Core) -> Vec<Effect> {
        let mut effects = Vec::new();
        let Some(kind) = self.pending_advance.take() else {
            return effects;
        };
        let current_id = core.cur_id();
        let next_id = self.dequeue_or_repeat(current_id.as_deref(), core);
        match (kind, next_id) {
            (PendingAdvance::Next, Some(id)) => {
                self.last_finished_track_id = None;
                self.handle_play_track(id, TrackStartMode::InQueue, core, &mut effects);
            }
            (PendingAdvance::Next, None) => {
                self.reset_playback(core, &mut effects);
                effects.push(Effect::Message(
                    "playback stopped (no next track)".to_string(),
                ));
            }
            (PendingAdvance::TrackFinished, Some(id)) if core.track(&id).is_some() => {
                self.last_finished_track_id = current_id;
                self.handle_play_track(id, TrackStartMode::InQueue, core, &mut effects);
            }
            (PendingAdvance::TrackFinished, next) => {
                self.stop_finished_sink(current_id, &mut effects);
                if let Some(id) = next {
                    self.handle_play_track(id, TrackStartMode::InQueue, core, &mut effects);
                }
            }
        }
        effects
    }

    pub(crate) fn begin_output_rebuild(&mut self, now: Instant, core: &Core) -> (u64, bool) {
        let saved_position = self.position_at(now);
        let was_playing = !self.is_paused
            && self.last_finished_track_id.is_none()
            && (self.has_sink || self.has_restore_target(core));
        self.preparing_track_id = None;
        self.has_sink = false;
        self.has_stream_handle = false;
        self.current_device_name = None;
        self.elapsed_before_pause = saved_position;
        self.playback_start = None;
        (saved_position, was_playing)
    }

    pub(crate) fn finish_output_rebuild(
        &mut self,
        device_name: String,
        restored_duration: Option<u64>,
        was_playing: bool,
        still_needs_remote_restore: bool,
        now: Instant,
    ) {
        self.has_stream_handle = true;
        self.current_device_name = Some(device_name);
        self.missing_device_since = None;
        if let Some(duration) = restored_duration {
            self.has_sink = true;
            self.current_duration = duration;
            self.is_paused = !was_playing;
            self.playback_start = was_playing.then_some(now);
            self.last_finished_track_id = None;
        }
        self.waiting_for_output_recovery = !self.has_sink && still_needs_remote_restore;
    }

    pub(crate) fn finish_remote_restore(&mut self, duration: u64, paused: bool, now: Instant) {
        self.has_sink = true;
        self.current_duration = duration;
        self.waiting_for_output_recovery = false;
        self.last_finished_track_id = None;
        self.is_paused = paused;
        self.playback_start = (!paused).then_some(now);
    }

    pub(crate) fn reset_for_file(&mut self, path: String, core: &Core) -> Vec<Effect> {
        let mut effects = Vec::new();
        self.reset_playback(core, &mut effects);
        self.current_file_path = Some(path);
        self.active_collection = None;
        self.disable_shuffle(&mut effects);
        effects
    }

    fn handle_play_track(
        &mut self,
        id: String,
        mode: TrackStartMode,
        core: &Core,
        effects: &mut Vec<Effect>,
    ) {
        if mode == TrackStartMode::ClearQueue {
            core.clear_queue();
            self.queue_before_shuffle = None;
        }
        let Some(track) = core.track(&id) else {
            effects.push(Effect::Message(
                "The selected track is no longer available".to_string(),
            ));
            return;
        };
        if mode != TrackStartMode::InQueue
            || !self
                .active_collection
                .as_mut()
                .is_some_and(|c| c.set_current(&id))
        {
            self.active_collection = None;
            self.disable_shuffle(effects);
        }

        self.preparing_track_id = None;
        self.current_file_path = track.path.as_ref().map(|p| p.to_string_lossy().to_string());
        self.current_duration = track.dur.unwrap_or(0);
        core.set_cur(Some(id.clone()));
        self.is_paused = false;
        self.elapsed_before_pause = 0;
        self.last_finished_track_id = None;
        self.waiting_for_output_recovery = false;
        self.clear_active_sink(effects);

        if !self.has_stream_handle || self.missing_device_since.is_some() {
            self.waiting_for_output_recovery = true;
            effects.push(Effect::Message(NO_OUTPUT_MSG.to_string()));
            return;
        }
        if track.is_sc() {
            effects.push(Effect::Message("Buffering YouTube audio...".to_string()));
        }
        self.preparing_track_id = Some(id.clone());
        effects.push(Effect::Prepare {
            id: id.clone(),
            offset: 0,
            paused: false,
            preserve_on_error: false,
        });
        effects.push(Effect::UpdateDiscord(id));
    }

    fn handle_play_collection(
        &mut self,
        ids: Vec<String>,
        start_index: usize,
        kind: CollectionKind,
        core: &Core,
        effects: &mut Vec<Effect>,
    ) {
        let Some((active, track_id)) =
            ActiveCollection::new(ids, start_index, kind, self.shuffle_enabled)
                .and_then(|a| a.current_id().map(ToOwned::to_owned).map(|id| (a, id)))
        else {
            effects.push(Effect::Message(
                "That collection does not contain any playable tracks".to_string(),
            ));
            return;
        };
        if !active.is_playlist() {
            self.disable_shuffle(effects);
        }
        sync_collection_queue(core, &active, &[]);
        self.active_collection = Some(active);
        self.last_finished_track_id = None;
        self.handle_play_track(track_id, TrackStartMode::InQueue, core, effects);
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_prepared(
        &mut self,
        id: String,
        offset: u64,
        paused: bool,
        preserve_existing_on_error: bool,
        result: Result<u64, String>,
        now: Instant,
        core: &Core,
        effects: &mut Vec<Effect>,
    ) {
        if self.preparing_track_id.as_deref() != Some(id.as_str()) {
            return;
        }
        self.preparing_track_id = None;
        match result {
            Ok(duration) => {
                self.last_finished_track_id = None;
                self.waiting_for_output_recovery = false;
                self.current_duration = duration;
                if let Some(track) = core.track(&id) {
                    self.current_file_path = track.path.map(|p| p.to_string_lossy().to_string());
                    core.set_cur(Some(id.clone()));
                    core.add_hist(id.clone());
                }
                self.has_sink = true;
                self.elapsed_before_pause = offset;
                self.is_paused = paused;
                self.empty_sink_since = None;
                self.playback_start = (!paused).then_some(now);
                effects.push(if paused {
                    Effect::PauseSink
                } else {
                    Effect::PlaySink
                });
                effects.push(Effect::Message("Playback started".to_string()));
                if self.autoplay
                    && core.track(&id).is_some_and(|t| t.is_playable_remote())
                    && core.q_ids().len() < AUTOPLAY_REFILL_THRESHOLD
                {
                    effects.push(Effect::SeedAutoplay {
                        seed_id: id,
                        sync: false,
                    });
                }
                effects.push(Effect::PrefetchNext);
            }
            Err(err) => {
                self.last_finished_track_id = None;
                self.waiting_for_output_recovery = false;
                if !preserve_existing_on_error {
                    self.has_sink = false;
                    self.playback_start = None;
                    self.is_paused = true;
                    effects.push(Effect::DropSink);
                } else if !self.has_sink || self.playback_start.is_none() {
                    // When an offline Resume (or Seek with no active sink) fails, revert to
                    // paused so `r` (`Resume`) can retry and the idle loop can sleep again.
                    self.is_paused = true;
                }
                effects.push(Effect::Message(err));
            }
        }
    }

    fn handle_pause(&mut self, now: Instant, core: &Core, effects: &mut Vec<Effect>) {
        self.preparing_track_id = None;
        if !self.is_paused
            && (self.has_sink
                || (self.has_restore_target(core) && self.last_finished_track_id.is_none()))
        {
            self.elapsed_before_pause = self.position_at(now);
            self.is_paused = true;
            self.playback_start = None;
            self.empty_sink_since = None;
            if self.has_sink {
                effects.push(Effect::PauseSink);
            }
        }
    }

    fn handle_resume(&mut self, now: Instant, core: &Core, effects: &mut Vec<Effect>) {
        if !self.is_paused {
            return;
        }
        let resume_pos = self.elapsed_before_pause;
        let remote_id = core
            .cur_id()
            .filter(|id| core.track(id).is_some_and(|t| t.is_sc()));
        let missing = self.missing_device_since.is_some();
        if !self.has_stream_handle || (missing && (!self.has_sink || remote_id.is_some())) {
            if self.has_restore_target(core) {
                self.is_paused = false;
                self.playback_start = None;
                self.waiting_for_output_recovery = true;
                if remote_id.is_some() && self.has_sink {
                    self.has_sink = false;
                    effects.push(Effect::DropSink);
                }
                effects.push(Effect::Message(NO_OUTPUT_MSG.to_string()));
            }
            return;
        }
        if let Some(id) = remote_id {
            self.is_paused = false;
            self.playback_start = None;
            effects.push(Effect::Message(
                "Refreshing YouTube audio stream...".to_string(),
            ));
            self.preparing_track_id = Some(id.clone());
            effects.push(Effect::Prepare {
                id,
                offset: resume_pos,
                paused: false,
                preserve_on_error: true,
            });
            return;
        }
        if !self.has_sink {
            effects.push(Effect::RestoreSink(resume_pos));
            return;
        }
        self.is_paused = false;
        self.playback_start = Some(now);
        effects.push(Effect::PlaySink);
    }

    fn handle_stop(&mut self, core: &Core, effects: &mut Vec<Effect>) {
        self.reset_playback(core, effects);
        self.active_collection = None;
        effects.push(Effect::ClearDiscord);
        self.disable_shuffle(effects);
    }

    fn reset_playback(&mut self, core: &Core, effects: &mut Vec<Effect>) {
        self.preparing_track_id = None;
        self.current_file_path = None;
        self.current_duration = 0;
        core.set_cur(None);
        self.is_paused = false;
        self.elapsed_before_pause = 0;
        self.last_finished_track_id = None;
        self.clear_active_sink(effects);
    }

    fn handle_next(&mut self, core: &Core, effects: &mut Vec<Effect>) {
        self.pending_advance = Some(PendingAdvance::Next);
        if self.autoplay && core.q_ids().len() < AUTOPLAY_REFILL_THRESHOLD {
            if let Some(seed_id) = core.cur_id() {
                effects.push(Effect::SeedAutoplay {
                    seed_id,
                    sync: true,
                });
                return;
            }
        }
        effects.extend(self.complete_advance(core));
    }

    fn handle_prev(&mut self, now: Instant, core: &Core, effects: &mut Vec<Effect>) {
        let current_id = core.cur_id();
        if self.position_at(now) > 3 && (current_id.is_some() || self.has_sink) {
            effects.push(Effect::RestartInPlace(current_id));
        } else if let Some(prev_id) = current_id
            .as_deref()
            .and_then(|id| core.prev_hist(Some(id)))
        {
            self.handle_play_track(prev_id, TrackStartMode::InQueue, core, effects);
        }
    }

    fn handle_toggle_shuffle(&mut self, core: &Core, effects: &mut Vec<Effect>) {
        if let Some(collection) = self.active_collection.as_mut() {
            self.shuffle_enabled = !self.shuffle_enabled;
            self.queue_before_shuffle = None;
            let extras = non_collection_queue_ids(core, collection);
            collection.rebuild_order(self.shuffle_enabled);
            sync_collection_queue(core, collection, &extras);
            effects.push(Effect::NotifyShuffle(self.shuffle_enabled));
            let state = if self.shuffle_enabled { "on" } else { "off" };
            effects.push(Effect::Message(format!("collection shuffle {state}")));
            return;
        }
        if self.autoplay {
            effects.push(Effect::Message(
                "shuffle is disabled for autoplay queue".to_string(),
            ));
            return;
        }
        if self.shuffle_enabled {
            if let Some(original) = self.queue_before_shuffle.take() {
                core.set_queue(original);
            }
            self.disable_shuffle(effects);
            effects.push(Effect::Message("queue shuffle off".to_string()));
            return;
        }
        let original = core.q_ids();
        if original.len() < 2 {
            effects.push(Effect::Message(
                "queue needs at least 2 tracks to shuffle".to_string(),
            ));
            return;
        }
        self.queue_before_shuffle = Some(original);
        if shuffle_queue(core) {
            self.shuffle_enabled = true;
            effects.push(Effect::NotifyShuffle(true));
            effects.push(Effect::Message("queue shuffle on".to_string()));
        }
    }

    fn handle_tick(
        &mut self,
        now: Instant,
        sink_empty: bool,
        available_devices: Option<Vec<String>>,
        stream_alive: bool,
        core: &Core,
        effects: &mut Vec<Effect>,
    ) {
        let current_pos = self.position_at(now);
        let effective_empty = self.has_sink
            && !self.is_paused
            && self.missing_device_since.is_none()
            && stream_alive
            && sink_empty;
        let mut playback_finished = playback_completion_confirmed(
            effective_empty,
            current_pos,
            self.current_duration,
            &mut self.empty_sink_since,
            now,
        );
        if playback_finished && self.current_duration > 0 {
            self.elapsed_before_pause = self.current_duration;
        }

        let dead_stream = self.has_stream_handle && !stream_alive;
        if let Some(devices) = available_devices {
            let device_lost = output_recovery_needed(
                self.has_stream_handle,
                self.current_device_name.as_deref(),
                &devices,
                &mut self.missing_device_since,
                now,
            );
            if (device_lost && (self.has_stream_handle || !devices.is_empty()))
                || (dead_stream && !devices.is_empty())
            {
                let previous_device_name = self.current_device_name.clone();
                self.push_recover_output(previous_device_name, now, core, effects);
                playback_finished = false;
            } else if self.missing_device_since.is_none() && stream_alive {
                // Only retry restoring onto the existing stream when its device is actually
                // present and alive; otherwise a deferred seek in the grace period would try
                // to open/seek a sink on the dead stream and block in Sink::try_seek.
                if self.waiting_for_output_recovery
                    && !self.has_sink
                    && self.preparing_track_id.is_none()
                    && self.has_restore_target(core)
                    && self.last_finished_track_id.is_none()
                {
                    effects.push(Effect::RetryOutputRestore);
                } else {
                    self.waiting_for_output_recovery = false;
                }
            }
        }

        if playback_finished {
            let current_id = core.cur_id();
            if current_id
                .as_deref()
                .is_some_and(|id| self.last_finished_track_id.as_deref() == Some(id))
            {
                return;
            }
            if self.repeat_mode == RepeatMode::One {
                if let Some(id) = current_id {
                    if core.track(&id).is_none() {
                        self.stop_finished_sink(Some(id.clone()), effects);
                    } else {
                        self.last_finished_track_id = Some(id.clone());
                    }
                    self.handle_play_track(id, TrackStartMode::InQueue, core, effects);
                } else {
                    self.stop_finished_sink(None, effects);
                }
                return;
            }
            self.pending_advance = Some(PendingAdvance::TrackFinished);
            if let (true, Some(seed_id)) = (
                self.autoplay && core.q_ids().len() < AUTOPLAY_REFILL_THRESHOLD,
                current_id,
            ) {
                effects.push(Effect::SeedAutoplay {
                    seed_id,
                    sync: true,
                });
                return;
            }
            effects.extend(self.complete_advance(core));
        }
    }

    fn dequeue_or_repeat(&mut self, current_id: Option<&str>, core: &Core) -> Option<String> {
        if let Some(next) = core.dequeue() {
            return Some(next);
        }
        if self.repeat_mode != RepeatMode::All {
            return None;
        }
        if let Some(collection) = self.active_collection.as_mut() {
            collection.restart_cycle(self.shuffle_enabled, core);
            sync_collection_queue(core, collection, &[]);
            return collection.current_id().map(ToOwned::to_owned);
        }
        current_id.map(ToOwned::to_owned)
    }

    fn disable_shuffle(&mut self, effects: &mut Vec<Effect>) {
        if self.shuffle_enabled {
            self.shuffle_enabled = false;
            effects.push(Effect::NotifyShuffle(false));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::track::{Acc, Track};
    use std::path::PathBuf;

    fn local_track(id: &str, dur: u64) -> Track {
        Track::new_local(
            id.to_string(),
            PathBuf::from(format!("/music/{id}.mp3")),
            format!("Title {id}"),
            Some("Artist".to_string()),
            Some(dur),
        )
    }

    fn remote_track(id: &str, dur: u64) -> Track {
        Track::new_sc(
            id.to_string(),
            format!("Remote {id}"),
            Some("Artist".to_string()),
            None,
            Some(dur),
            Some(format!("https://example.com/{id}")),
            None,
            None,
            Some(Acc::Play),
        )
    }

    fn start_and_prepare(state: &mut PlayerState, core: &Core, id: &str, dur: u64, now: Instant) {
        let effects = state.apply(
            Event::PlayTrack(id.to_string(), TrackStartMode::InQueue),
            core,
        );
        assert!(effects
            .iter()
            .any(|e| matches!(e, Effect::Prepare { id: pid, .. } if pid == id)));
        state.apply(
            Event::Prepared {
                id: id.to_string(),
                offset: 0,
                paused: false,
                preserve_on_error: false,
                result: Ok(dur),
                now,
            },
            core,
        );
    }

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

    #[test]
    fn next_and_prev_with_repeat_off_all_one() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 120), local_track("b", 120)]);
        let mut state = PlayerState::new(false, true, Some("Speakers".to_string()));
        let now = Instant::now();

        // Repeat Off: Next advances through queue, then stops when empty.
        core.enqueue("b".to_string());
        start_and_prepare(&mut state, &core, "a", 120, now);
        state.apply(Event::Next, &core);
        assert_eq!(core.cur_id().as_deref(), Some("b"));
        state.apply(
            Event::Prepared {
                id: "b".to_string(),
                offset: 0,
                paused: false,
                preserve_on_error: false,
                result: Ok(120),
                now,
            },
            &core,
        );

        // Prev within 3 seconds goes to previous track in history.
        let prev_effects = state.apply(Event::Prev(now + Duration::from_secs(2)), &core);
        assert_eq!(core.cur_id().as_deref(), Some("a"));
        assert!(prev_effects
            .iter()
            .any(|e| matches!(e, Effect::Prepare { id, .. } if id == "a")));
        state.apply(
            Event::Prepared {
                id: "a".to_string(),
                offset: 0,
                paused: false,
                preserve_on_error: false,
                result: Ok(120),
                now,
            },
            &core,
        );

        // Prev after 3 seconds restarts current track in place.
        let restart_effects = state.apply(Event::Prev(now + Duration::from_secs(10)), &core);
        assert!(restart_effects
            .iter()
            .any(|e| matches!(e, Effect::RestartInPlace(Some(id)) if id == "a")));

        // Repeat Off with empty queue stops playback on Next.
        let stop_effects = state.apply(Event::Next, &core);
        assert_eq!(core.cur_id(), None);
        assert!(stop_effects
            .iter()
            .any(|e| matches!(e, Effect::Message(m) if m.contains("no next track"))));

        // Repeat All with single track restarts the same track on Next.
        start_and_prepare(&mut state, &core, "a", 120, now);
        state.apply(Event::ToggleRepeat, &core);
        assert_eq!(state.repeat_mode, RepeatMode::All);
        let repeat_all_effects = state.apply(Event::Next, &core);
        assert!(repeat_all_effects
            .iter()
            .any(|e| matches!(e, Effect::Prepare { id, .. } if id == "a")));

        // Repeat One restarts current track when it finishes.
        state.apply(Event::ToggleRepeat, &core);
        assert_eq!(state.repeat_mode, RepeatMode::One);
        start_and_prepare(&mut state, &core, "a", 10, now);
        let finish_effects = state.apply(
            Event::Tick {
                now: now + Duration::from_secs(10),
                sink_empty: true,
                available_devices: None,
                stream_alive: true,
            },
            &core,
        );
        assert!(finish_effects
            .iter()
            .any(|e| matches!(e, Effect::Prepare { id, .. } if id == "a")));
    }

    #[test]
    fn shuffle_on_and_off_inside_collection() {
        let core = Core::new();
        let ids: Vec<String> = (1..=5).map(|i| format!("t{i}")).collect();
        core.put_tracks(ids.iter().map(|id| local_track(id, 100)).collect());
        core.put_tracks(vec![local_track("extra", 100)]);
        let mut state = PlayerState::new(false, true, Some("Speakers".to_string()));

        state.apply(
            Event::PlayCollection(ids.clone(), 0, CollectionKind::Playlist),
            &core,
        );
        assert_eq!(core.cur_id().as_deref(), Some("t1"));
        assert_eq!(core.q_ids(), vec!["t2", "t3", "t4", "t5"]);

        // External non-collection track queued after collection.
        core.enqueue("extra".to_string());

        // Turn shuffle on: keeps collection tracks + trailing extra.
        let on_effects = state.apply(Event::ToggleShuffle, &core);
        assert!(state.shuffle_enabled);
        assert!(on_effects.contains(&Effect::NotifyShuffle(true)));
        let shuffled = core.q_ids();
        assert_eq!(shuffled.last().map(String::as_str), Some("extra"));
        let mut shuffled_col: Vec<_> = shuffled[..4].to_vec();
        shuffled_col.sort();
        assert_eq!(shuffled_col, vec!["t2", "t3", "t4", "t5"]);

        // Turn shuffle off: restores original collection order with trailing extra.
        let off_effects = state.apply(Event::ToggleShuffle, &core);
        assert!(!state.shuffle_enabled);
        assert!(off_effects.contains(&Effect::NotifyShuffle(false)));
        assert_eq!(core.q_ids(), vec!["t2", "t3", "t4", "t5", "extra"]);
    }

    #[test]
    fn autoplay_refills_at_threshold() {
        let core = Core::new();
        let tracks: Vec<Track> = (0..=AUTOPLAY_REFILL_THRESHOLD)
            .map(|i| remote_track(&format!("r{i}"), 180))
            .collect();
        core.put_tracks(tracks);
        let mut state = PlayerState::new(true, true, Some("Speakers".to_string()));
        let now = Instant::now();

        // At threshold (4 queued): Prepared should NOT trigger autoplay seed.
        for i in 1..=AUTOPLAY_REFILL_THRESHOLD {
            core.enqueue(format!("r{i}"));
        }
        state.apply(
            Event::PlayTrack("r0".to_string(), TrackStartMode::InQueue),
            &core,
        );
        let effects_at_threshold = state.apply(
            Event::Prepared {
                id: "r0".to_string(),
                offset: 0,
                paused: false,
                preserve_on_error: false,
                result: Ok(180),
                now,
            },
            &core,
        );
        assert!(!effects_at_threshold
            .iter()
            .any(|e| matches!(e, Effect::SeedAutoplay { .. })));

        // Below threshold (3 queued): Next triggers sync SeedAutoplay before advancing.
        core.dequeue();
        assert_eq!(core.q_ids().len(), AUTOPLAY_REFILL_THRESHOLD - 1);
        let next_effects = state.apply(Event::Next, &core);
        assert!(next_effects.contains(&Effect::SeedAutoplay {
            seed_id: "r0".to_string(),
            sync: true,
        }));
    }

    #[test]
    fn track_does_not_finish_while_paused() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 10), local_track("b", 10)]);
        core.enqueue("b".to_string());
        let mut state = PlayerState::new(false, true, Some("Speakers".to_string()));
        let now = Instant::now();

        start_and_prepare(&mut state, &core, "a", 10, now);
        state.apply(Event::Pause(now + Duration::from_secs(5)), &core);
        assert!(state.is_paused);

        let effects = state.apply(
            Event::Tick {
                now: now + Duration::from_secs(20),
                sink_empty: true,
                available_devices: None,
                stream_alive: true,
            },
            &core,
        );
        assert!(effects.is_empty());
        assert_eq!(core.cur_id().as_deref(), Some("a"));
        assert_eq!(core.q_ids(), vec!["b"]);
    }

    #[test]
    fn device_loss_and_recovery_preserves_track_and_position() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 120)]);
        let mut state = PlayerState::new(false, true, Some("Headphones".to_string()));
        let now = Instant::now();

        start_and_prepare(&mut state, &core, "a", 120, now);
        let t_lost = now + Duration::from_secs(17);

        // First missing observation starts grace timer without recovering yet.
        let first = state.apply(
            Event::Tick {
                now: t_lost,
                sink_empty: false,
                available_devices: Some(vec!["Speakers".to_string()]),
                stream_alive: true,
            },
            &core,
        );
        assert!(first.is_empty());

        // After OUTPUT_DEVICE_MISSING_GRACE, recovery preserves track & position.
        let t_recover = t_lost + OUTPUT_DEVICE_MISSING_GRACE;
        let second = state.apply(
            Event::Tick {
                now: t_recover,
                sink_empty: false,
                available_devices: Some(vec!["Speakers".to_string()]),
                stream_alive: true,
            },
            &core,
        );
        assert_eq!(
            second,
            vec![Effect::RecoverOutput {
                previous_device: Some("Headphones".to_string()),
                saved_pos: 19,
                was_playing: true,
            }]
        );
        assert_eq!(core.cur_id().as_deref(), Some("a"));
        assert_eq!(state.elapsed_before_pause, 19);

        state.finish_output_rebuild("Speakers".to_string(), Some(120), true, false, t_recover);
        assert!(state.has_stream_handle);
        assert!(state.has_sink);
        assert_eq!(state.current_device_name.as_deref(), Some("Speakers"));
        assert_eq!(state.position_at(t_recover), 19);
    }

    #[test]
    fn failed_device_switch_marks_recovery_and_recovers_playing() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 120)]);
        let mut state = PlayerState::new(false, true, Some("Speakers".to_string()));
        let now = Instant::now();

        start_and_prepare(&mut state, &core, "a", 120, now);
        let t_switch = now + Duration::from_secs(25);
        let (saved_pos, was_playing) = state.begin_output_rebuild(t_switch, &core);
        assert_eq!(saved_pos, 25);
        assert!(was_playing);

        state.mark_output_unavailable();
        assert!(state.needs_polling());
        assert!(!state.has_stream_handle);

        let tick_effects = state.apply(
            Event::Tick {
                now: t_switch + Duration::from_millis(750),
                sink_empty: false,
                available_devices: Some(vec!["Speakers".to_string()]),
                stream_alive: false,
            },
            &core,
        );
        assert_eq!(
            tick_effects,
            vec![Effect::RecoverOutput {
                previous_device: None,
                saved_pos: 25,
                was_playing: true,
            }]
        );
        state.finish_output_rebuild(
            "Speakers".to_string(),
            Some(120),
            true,
            false,
            t_switch + Duration::from_millis(750),
        );
        assert!(!state.is_paused);
        assert!(!state.needs_polling());
        assert_eq!(state.position_at(t_switch + Duration::from_millis(750)), 25);
    }

    #[test]
    fn paused_wake_recovers_before_seek_or_prev_and_defers_on_empty_listing() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 120)]);
        let mut state = PlayerState::new(false, true, Some("Headphones".to_string()));
        let now = Instant::now();

        start_and_prepare(&mut state, &core, "a", 120, now);
        state.apply(Event::Pause(now + Duration::from_secs(20)), &core);
        assert!(!state.needs_polling());

        // Another device exists when unplugged while paused -> recover immediately on wake.
        let wake = state.sync_output_on_wake(
            &["Speakers".to_string()],
            false,
            true,
            now + Duration::from_secs(30),
            &core,
        );
        assert_eq!(
            wake,
            vec![Effect::RecoverOutput {
                previous_device: Some("Headphones".to_string()),
                saved_pos: 20,
                was_playing: false,
            }]
        );
        state.finish_output_rebuild(
            "Speakers".to_string(),
            Some(120),
            false,
            false,
            now + Duration::from_secs(30),
        );
        assert!(state.is_paused);
        assert_eq!(state.current_device_name.as_deref(), Some("Speakers"));

        // If only device disappeared (empty listing), wake does not switch immediately,
        // and defer_sink_seek keeps the target position without calling try_seek on a dead sink.
        let empty_wake =
            state.sync_output_on_wake(&[], false, true, now + Duration::from_secs(35), &core);
        assert!(empty_wake.is_empty());
        assert!(state.missing_device_since.is_some());
        assert!(state.needs_polling());
        state.defer_sink_seek(45, false, &core);
        assert!(!state.has_sink);
        assert_eq!(state.elapsed_before_pause, 45);
        assert!(state.is_paused);
        assert!(state.waiting_for_output_recovery);
    }

    #[test]
    fn stopped_wake_recovers_before_playing_new_track() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 120)]);
        let mut state = PlayerState::new(false, true, Some("Headphones".to_string()));
        let now = Instant::now();

        assert!(!state.needs_polling());
        let wake = state.sync_output_on_wake(
            &["Speakers".to_string()],
            false,
            true,
            now + Duration::from_secs(10),
            &core,
        );
        assert_eq!(
            wake,
            vec![Effect::RecoverOutput {
                previous_device: Some("Headphones".to_string()),
                saved_pos: 0,
                was_playing: false,
            }]
        );
        state.finish_output_rebuild(
            "Speakers".to_string(),
            None,
            false,
            false,
            now + Duration::from_secs(10),
        );
        assert_eq!(state.current_device_name.as_deref(), Some("Speakers"));

        let play = state.apply(
            Event::PlayTrack("a".to_string(), TrackStartMode::InQueue),
            &core,
        );
        assert!(play
            .iter()
            .any(|e| matches!(e, Effect::Prepare { id, .. } if id == "a")));
    }

    #[test]
    fn paused_unplug_only_device_resume_remembers_playing_when_replugged() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 120)]);
        let mut state = PlayerState::new(false, true, Some("Headphones".to_string()));
        let now = Instant::now();

        start_and_prepare(&mut state, &core, "a", 120, now);
        state.apply(Event::Pause(now + Duration::from_secs(15)), &core);

        let t_resume = now + Duration::from_secs(20);
        assert!(state
            .sync_output_on_wake(&[], true, true, t_resume, &core)
            .is_empty());
        state.apply(Event::Resume(t_resume), &core);
        assert!(!state.is_paused);

        let t_lost = t_resume + OUTPUT_DEVICE_MISSING_GRACE;
        let recover = state.apply(
            Event::Tick {
                now: t_lost,
                sink_empty: false,
                available_devices: Some(vec![]),
                stream_alive: false,
            },
            &core,
        );
        assert_eq!(
            recover,
            vec![Effect::RecoverOutput {
                previous_device: Some("Headphones".to_string()),
                saved_pos: 17,
                was_playing: true,
            }]
        );
        state.mark_output_unavailable();
        assert!(!state.is_paused);

        let t_replug = t_lost + Duration::from_secs(5);
        let replug = state.apply(
            Event::Tick {
                now: t_replug,
                sink_empty: false,
                available_devices: Some(vec!["Speakers".to_string()]),
                stream_alive: false,
            },
            &core,
        );
        assert_eq!(
            replug,
            vec![Effect::RecoverOutput {
                previous_device: None,
                saved_pos: 17,
                was_playing: true,
            }]
        );
        state.finish_output_rebuild("Speakers".to_string(), Some(120), true, false, t_replug);
        assert!(!state.is_paused);
        assert!(state.has_sink);
        assert_eq!(state.position_at(t_replug), 17);
    }

    #[test]
    fn resume_with_momentary_empty_device_list_does_not_switch_devices() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 120)]);
        let mut state = PlayerState::new(false, true, Some("Headphones".to_string()));
        let now = Instant::now();

        start_and_prepare(&mut state, &core, "a", 120, now);
        state.apply(Event::Pause(now + Duration::from_secs(10)), &core);

        let t_resume = now + Duration::from_secs(12);
        let wake = state.sync_output_on_wake(&[], true, true, t_resume, &core);
        assert!(wake.is_empty());
        let resume_effects = state.apply(Event::Resume(t_resume), &core);
        assert_eq!(resume_effects, vec![Effect::PlaySink]);
        assert_eq!(state.current_device_name.as_deref(), Some("Headphones"));

        let next_tick = state.apply(
            Event::Tick {
                now: t_resume + Duration::from_millis(750),
                sink_empty: false,
                available_devices: Some(vec!["Speakers".to_string(), "Headphones".to_string()]),
                stream_alive: true,
            },
            &core,
        );
        assert!(next_tick.is_empty());
        assert_eq!(state.current_device_name.as_deref(), Some("Headphones"));
        assert!(state.missing_device_since.is_none());
    }

    #[test]
    fn last_track_finish_drops_sink_and_lets_loop_sleep() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 10)]);
        let mut state = PlayerState::new(false, true, Some("Speakers".to_string()));
        let now = Instant::now();

        start_and_prepare(&mut state, &core, "a", 10, now);
        let finish_effects = state.apply(
            Event::Tick {
                now: now + Duration::from_secs(10),
                sink_empty: true,
                available_devices: None,
                stream_alive: true,
            },
            &core,
        );
        assert!(finish_effects.contains(&Effect::DropSink));
        assert!(!state.has_sink);
        assert!(!state.needs_polling());
        assert_eq!(state.last_finished_track_id.as_deref(), Some("a"));

        // Subsequent device check when already finished must not restart the finished track.
        let (_pos, was_playing) = state.begin_output_rebuild(now + Duration::from_secs(20), &core);
        assert!(!was_playing);
    }

    #[test]
    fn unplug_only_device_seek_does_not_restore_dead_stream_during_grace() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 120)]);
        let mut state = PlayerState::new(false, true, Some("Headphones".to_string()));
        let now = Instant::now();

        start_and_prepare(&mut state, &core, "a", 120, now);
        let t_unplug = now + Duration::from_secs(10);
        assert!(state
            .sync_output_on_wake(&[], false, false, t_unplug, &core)
            .is_empty());
        assert_eq!(state.missing_device_since, Some(t_unplug));

        state.defer_sink_seek(45, false, &core);
        assert!(!state.has_sink);
        assert_eq!(state.elapsed_before_pause, 45);
        assert!(state.waiting_for_output_recovery);

        // Next tick within the grace period must not restore onto the dead stream or drop recovery.
        let grace_tick = state.apply(
            Event::Tick {
                now: t_unplug + Duration::from_millis(750),
                sink_empty: false,
                available_devices: Some(vec![]),
                stream_alive: false,
            },
            &core,
        );
        assert!(grace_tick.is_empty());
        assert!(state.waiting_for_output_recovery);
        assert_eq!(state.missing_device_since, Some(t_unplug));

        // Once grace expires, recovery runs with saved_pos instead of seeking the dead sink.
        let expired_tick = state.apply(
            Event::Tick {
                now: t_unplug + OUTPUT_DEVICE_MISSING_GRACE,
                sink_empty: false,
                available_devices: Some(vec![]),
                stream_alive: false,
            },
            &core,
        );
        assert_eq!(
            expired_tick,
            vec![Effect::RecoverOutput {
                previous_device: Some("Headphones".to_string()),
                saved_pos: 45,
                was_playing: true,
            }]
        );
    }

    #[test]
    fn pause_unplug_replug_same_device_name_recovers_dead_stream() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 120)]);
        let mut state = PlayerState::new(false, true, Some("Headphones".to_string()));
        let now = Instant::now();

        start_and_prepare(&mut state, &core, "a", 120, now);
        state.apply(Event::Pause(now + Duration::from_secs(20)), &core);

        // Normal wake when the stream is still alive must not trigger a stream rebuild.
        let healthy_wake = state.sync_output_on_wake(
            &["Headphones".to_string()],
            true,
            true,
            now + Duration::from_secs(25),
            &core,
        );
        assert!(healthy_wake.is_empty());

        // Same device name after pause -> unplug -> replug must still recover because stream died.
        let t_replugged = now + Duration::from_secs(30);
        let dead_wake =
            state.sync_output_on_wake(&["Headphones".to_string()], false, true, t_replugged, &core);
        assert_eq!(
            dead_wake,
            vec![Effect::RecoverOutput {
                previous_device: Some("Headphones".to_string()),
                saved_pos: 20,
                was_playing: false,
            }]
        );
        state.finish_output_rebuild(
            "Headphones".to_string(),
            Some(120),
            false,
            false,
            t_replugged,
        );
        assert_eq!(
            state.apply(Event::Resume(t_replugged), &core),
            vec![Effect::PlaySink]
        );
        assert!(!state.is_paused);
        assert_eq!(state.position_at(t_replugged), 20);

        // Replugging the same device name between active ticks must also trigger recovery.
        let t_tick_replug = t_replugged + Duration::from_secs(5);
        let tick_recover = state.apply(
            Event::Tick {
                now: t_tick_replug,
                sink_empty: false,
                available_devices: Some(vec!["Headphones".to_string()]),
                stream_alive: false,
            },
            &core,
        );
        assert_eq!(
            tick_recover,
            vec![Effect::RecoverOutput {
                previous_device: Some("Headphones".to_string()),
                saved_pos: 25,
                was_playing: true,
            }]
        );
    }

    #[test]
    fn offline_youtube_resume_failure_restores_paused_state_for_r_retry() {
        let core = Core::new();
        core.put_tracks(vec![remote_track("yt1", 180)]);
        let mut state = PlayerState::new(false, true, Some("Speakers".to_string()));
        let now = Instant::now();

        start_and_prepare(&mut state, &core, "yt1", 180, now);
        state.apply(Event::Pause(now + Duration::from_secs(30)), &core);

        // Resume while offline fails stream preparation while keeping the old paused sink.
        let resume_1 = state.apply(Event::Resume(now + Duration::from_secs(35)), &core);
        assert!(resume_1.contains(&Effect::Prepare {
            id: "yt1".to_string(),
            offset: 30,
            paused: false,
            preserve_on_error: true,
        }));
        let failed = state.apply(
            Event::Prepared {
                id: "yt1".to_string(),
                offset: 30,
                paused: false,
                preserve_on_error: true,
                result: Err("network unreachable".to_string()),
                now: now + Duration::from_secs(36),
            },
            &core,
        );
        assert_eq!(
            failed,
            vec![Effect::Message("network unreachable".to_string())]
        );
        assert!(state.is_paused);
        assert!(state.has_sink);
        assert!(state.playback_start.is_none());
        assert!(!state.needs_polling());

        // Pressing `r` (Event::Resume) must retry refreshing from 30s instead of no-oping.
        let resume_2 = state.apply(Event::Resume(now + Duration::from_secs(40)), &core);
        assert_eq!(
            resume_2,
            vec![
                Effect::Message("Refreshing YouTube audio stream...".to_string()),
                Effect::Prepare {
                    id: "yt1".to_string(),
                    offset: 30,
                    paused: false,
                    preserve_on_error: true,
                },
            ]
        );
        let t_ok = now + Duration::from_secs(41);
        let ok = state.apply(
            Event::Prepared {
                id: "yt1".to_string(),
                offset: 30,
                paused: false,
                preserve_on_error: true,
                result: Ok(180),
                now: t_ok,
            },
            &core,
        );
        assert!(ok.contains(&Effect::PlaySink));
        assert!(!state.is_paused);
        assert_eq!(state.position_at(t_ok), 30);

        // Initial PlayTrack failure offline must also leave is_paused = true so `r` can retry.
        let core2 = Core::new();
        core2.put_tracks(vec![remote_track("yt2", 180)]);
        let mut state2 = PlayerState::new(false, true, Some("Speakers".to_string()));
        state2.apply(
            Event::PlayTrack("yt2".to_string(), TrackStartMode::InQueue),
            &core2,
        );
        state2.apply(
            Event::Prepared {
                id: "yt2".to_string(),
                offset: 0,
                paused: false,
                preserve_on_error: false,
                result: Err("offline".to_string()),
                now,
            },
            &core2,
        );
        assert!(state2.is_paused);
        assert!(!state2.has_sink);
        assert!(state2
            .apply(Event::Resume(now + Duration::from_secs(5)), &core2)
            .iter()
            .any(|e| matches!(e, Effect::Prepare { id, offset: 0, .. } if id == "yt2")));
    }

    #[test]
    fn unplug_only_device_wait_then_next_and_replug_resumes_playback() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 120), local_track("b", 120)]);
        core.enqueue("b".to_string());
        let mut state = PlayerState::new(false, true, Some("Headphones".to_string()));
        let now = Instant::now();

        start_and_prepare(&mut state, &core, "a", 120, now);

        // Unplug the only output device and wait past the 2s grace period (5s total).
        let t_unplug = now + Duration::from_secs(10);
        assert!(state
            .apply(
                Event::Tick {
                    now: t_unplug,
                    sink_empty: false,
                    available_devices: Some(vec![]),
                    stream_alive: false,
                },
                &core,
            )
            .is_empty());

        let t_lost = t_unplug + OUTPUT_DEVICE_MISSING_GRACE;
        let recover = state.apply(
            Event::Tick {
                now: t_lost,
                sink_empty: false,
                available_devices: Some(vec![]),
                stream_alive: false,
            },
            &core,
        );
        assert_eq!(
            recover,
            vec![Effect::RecoverOutput {
                previous_device: Some("Headphones".to_string()),
                saved_pos: 12,
                was_playing: true,
            }]
        );
        state.mark_output_unavailable();
        assert!(!state.has_stream_handle);
        assert!(state.missing_device_since.is_none());

        // Press Next 5s after unplugging: must preserve waiting_for_output_recovery so the loop
        // keeps polling instead of going to sleep.
        let next_effects = state.apply(Event::Next, &core);
        assert_eq!(core.cur_id().as_deref(), Some("b"));
        assert!(next_effects.contains(&Effect::DropSink));
        assert!(next_effects.contains(&Effect::Message(
            "No audio output available; waiting for another device".to_string()
        )));
        assert!(state.waiting_for_output_recovery);
        assert!(state.needs_polling());
        assert!(!state.is_paused);

        // While still unplugged, ticks must keep recovery pending without sleeping.
        let t_still_out = t_unplug + Duration::from_secs(6);
        assert!(state
            .apply(
                Event::Tick {
                    now: t_still_out,
                    sink_empty: false,
                    available_devices: Some(vec![]),
                    stream_alive: false,
                },
                &core,
            )
            .is_empty());
        assert!(state.needs_polling());

        // Reconnect the device: recovery must rebuild output and start playing track "b".
        let t_replug = t_unplug + Duration::from_secs(7);
        let replug = state.apply(
            Event::Tick {
                now: t_replug,
                sink_empty: false,
                available_devices: Some(vec!["Headphones".to_string()]),
                stream_alive: false,
            },
            &core,
        );
        assert_eq!(
            replug,
            vec![Effect::RecoverOutput {
                previous_device: None,
                saved_pos: 0,
                was_playing: true,
            }]
        );
        state.finish_output_rebuild("Headphones".to_string(), Some(120), true, false, t_replug);
        assert!(!state.is_paused);
        assert!(state.has_sink);
        assert!(!state.needs_polling());
        assert_eq!(core.cur_id().as_deref(), Some("b"));
    }

    #[test]
    fn start_without_output_device_play_then_connect_starts_playback() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 120)]);
        let mut state = PlayerState::new(false, false, None);
        let now = Instant::now();
        assert!(state.needs_polling());

        let play = state.apply(
            Event::PlayTrack("a".to_string(), TrackStartMode::Direct),
            &core,
        );
        assert_eq!(core.cur_id().as_deref(), Some("a"));
        assert!(play.contains(&Effect::Message(
            "No audio output available; waiting for another device".to_string()
        )));
        assert!(state.waiting_for_output_recovery);
        assert!(state.needs_polling());
        assert!(!state.is_paused);

        let t_connect = now + Duration::from_secs(2);
        let connect = state.apply(
            Event::Tick {
                now: t_connect,
                sink_empty: false,
                available_devices: Some(vec!["Speakers".to_string()]),
                stream_alive: false,
            },
            &core,
        );
        assert_eq!(
            connect,
            vec![Effect::RecoverOutput {
                previous_device: None,
                saved_pos: 0,
                was_playing: true,
            }]
        );
        state.finish_output_rebuild("Speakers".to_string(), Some(120), true, false, t_connect);
        assert!(!state.is_paused);
        assert!(state.has_sink);
        assert!(!state.needs_polling());
    }

    #[test]
    fn transient_device_listing_drop_while_awake_respects_grace_period() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 120)]);
        let mut state = PlayerState::new(false, true, Some("Headphones".to_string()));
        let now = Instant::now();

        start_and_prepare(&mut state, &core, "a", 120, now);

        // Single transient listing missing Headphones while another device is present and the
        // stream is alive must NOT switch devices on an awake command (e.g., VolumeUp).
        let t_glitch = now + Duration::from_secs(5);
        let glitch =
            state.sync_output_on_wake(&["Speakers".to_string()], true, false, t_glitch, &core);
        assert!(glitch.is_empty());
        assert_eq!(state.current_device_name.as_deref(), Some("Headphones"));
        assert_eq!(state.missing_device_since, Some(t_glitch));

        // Still inside the 2s grace period: must still wait without switching.
        let t_before_grace = t_glitch + OUTPUT_DEVICE_MISSING_GRACE - Duration::from_millis(1);
        assert!(state
            .sync_output_on_wake(
                &["Speakers".to_string()],
                true,
                false,
                t_before_grace,
                &core
            )
            .is_empty());

        // When the next listing sees Headphones again, grace timer clears with zero switch.
        let t_cleared = t_before_grace + Duration::from_millis(100);
        assert!(state
            .apply(
                Event::Tick {
                    now: t_cleared,
                    sink_empty: false,
                    available_devices: Some(vec!["Headphones".to_string(), "Speakers".to_string()]),
                    stream_alive: true,
                },
                &core,
            )
            .is_empty());
        assert_eq!(state.current_device_name.as_deref(), Some("Headphones"));
        assert!(state.missing_device_since.is_none());

        // Genuine device loss while awake still switches once the 2s grace period elapses.
        let t_lost = t_cleared + Duration::from_secs(2);
        assert!(state
            .sync_output_on_wake(&["Speakers".to_string()], true, false, t_lost, &core)
            .is_empty());
        let recover = state.sync_output_on_wake(
            &["Speakers".to_string()],
            true,
            false,
            t_lost + OUTPUT_DEVICE_MISSING_GRACE,
            &core,
        );
        assert_eq!(
            recover,
            vec![Effect::RecoverOutput {
                previous_device: Some("Headphones".to_string()),
                saved_pos: 11,
                was_playing: true,
            }]
        );
    }

    #[test]
    fn sync_output_on_wake_skips_grace_when_asleep_or_stream_dead() {
        let core = Core::new();
        core.put_tracks(vec![local_track("a", 120)]);
        let now = Instant::now();

        // Loop was asleep (paused) and device disappeared while another device is available.
        let mut asleep_state = PlayerState::new(false, true, Some("Headphones".to_string()));
        start_and_prepare(&mut asleep_state, &core, "a", 120, now);
        asleep_state.apply(Event::Pause(now + Duration::from_secs(10)), &core);
        let asleep_wake = asleep_state.sync_output_on_wake(
            &["Speakers".to_string()],
            true,
            true,
            now + Duration::from_secs(11),
            &core,
        );
        assert_eq!(
            asleep_wake,
            vec![Effect::RecoverOutput {
                previous_device: Some("Headphones".to_string()),
                saved_pos: 10,
                was_playing: false,
            }]
        );

        // Loop was awake, active stream is confirmed dead, and another device is available.
        let mut dead_state = PlayerState::new(false, true, Some("Headphones".to_string()));
        start_and_prepare(&mut dead_state, &core, "a", 120, now);
        let dead_wake = dead_state.sync_output_on_wake(
            &["Speakers".to_string()],
            false,
            false,
            now + Duration::from_secs(15),
            &core,
        );
        assert_eq!(
            dead_wake,
            vec![Effect::RecoverOutput {
                previous_device: Some("Headphones".to_string()),
                saved_pos: 15,
                was_playing: true,
            }]
        );
    }

    #[test]
    fn removing_playing_track_folder_advances_queue_and_sleeps_when_done() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let dir_keep = tempfile::tempdir().unwrap();
        std::fs::write(dir1.path().join("a.mp3"), b"").unwrap();
        std::fs::write(dir2.path().join("b.mp3"), b"").unwrap();
        std::fs::write(dir_keep.path().join("c.mp3"), b"").unwrap();

        let core = Core::new();
        assert_eq!(
            core.add_scan_path(dir1.path().to_str().unwrap()).unwrap(),
            1
        );
        assert_eq!(
            core.add_scan_path(dir2.path().to_str().unwrap()).unwrap(),
            1
        );
        assert_eq!(
            core.add_scan_path(dir_keep.path().to_str().unwrap())
                .unwrap(),
            1
        );
        let id_for = |dir: &tempfile::TempDir| {
            core.ids_local()
                .into_iter()
                .find(|id| id.contains(dir.path().to_str().unwrap()))
                .unwrap()
        };
        let id_a = id_for(&dir1);
        let id_b = id_for(&dir2);
        let id_c = id_for(&dir_keep);

        let mut state = PlayerState::new(false, true, Some("Speakers".to_string()));
        let now = Instant::now();
        core.enqueue(id_b.clone());
        start_and_prepare(&mut state, &core, &id_a, 10, now);

        // Removing the folder of the currently playing song triggers purge_dead(), which clears
        // core.cur_id() while keeping queued tracks from other folders.
        core.remove_scan_path(0).unwrap();
        assert_eq!(core.cur_id(), None);
        assert!(core.track(&id_a).is_none());
        assert_eq!(core.q_ids(), vec![id_b.clone()]);

        // Prev after 3s still restarts the active sink even when cur_id was cleared.
        let prev_effects = state.apply(Event::Prev(now + Duration::from_secs(5)), &core);
        assert_eq!(prev_effects, vec![Effect::RestartInPlace(None)]);

        // When the playing track ends, playback must still advance to the next queued track.
        let advance_effects = state.apply(
            Event::Tick {
                now: now + Duration::from_secs(10),
                sink_empty: true,
                available_devices: None,
                stream_alive: true,
            },
            &core,
        );
        assert_eq!(core.cur_id().as_deref(), Some(id_b.as_str()));
        assert!(advance_effects
            .iter()
            .any(|e| matches!(e, Effect::Prepare { id, .. } if id == &id_b)));
        state.apply(
            Event::Prepared {
                id: id_b.clone(),
                offset: 0,
                paused: false,
                preserve_on_error: false,
                result: Ok(10),
                now: now + Duration::from_secs(10),
            },
            &core,
        );

        // RepeatOne stops cleanly instead of advancing or polling when the playing folder vanishes.
        state.apply(Event::ToggleRepeat, &core);
        state.apply(Event::ToggleRepeat, &core);
        assert_eq!(state.repeat_mode, RepeatMode::One);
        core.enqueue(id_c.clone());
        core.remove_scan_path(0).unwrap();
        assert_eq!(core.cur_id(), None);
        let repeat_one_end = state.apply(
            Event::Tick {
                now: now + Duration::from_secs(20),
                sink_empty: true,
                available_devices: None,
                stream_alive: true,
            },
            &core,
        );
        assert_eq!(repeat_one_end, vec![Effect::DropSink]);
        assert!(!state.has_sink);
        assert!(!state.needs_polling());
        assert!(!state.has_restore_target(&core));
        assert_eq!(core.q_ids(), vec![id_c.clone()]);

        // RepeatOff with an empty queue after folder removal also drops the sink and lets the loop
        // sleep without trying to restart the removed file on a later device rebuild.
        core.clear_queue();
        state.apply(Event::ToggleRepeat, &core);
        assert_eq!(state.repeat_mode, RepeatMode::Off);
        start_and_prepare(&mut state, &core, &id_c, 10, now + Duration::from_secs(25));
        core.remove_scan_path(0).unwrap();
        let finish_effects = state.apply(
            Event::Tick {
                now: now + Duration::from_secs(35),
                sink_empty: true,
                available_devices: None,
                stream_alive: true,
            },
            &core,
        );
        assert_eq!(finish_effects, vec![Effect::DropSink]);
        assert!(!state.has_sink);
        assert!(!state.needs_polling());
        assert!(!state.has_restore_target(&core));
        let (_pos, was_playing) = state.begin_output_rebuild(now + Duration::from_secs(40), &core);
        assert!(!was_playing);
    }
}
