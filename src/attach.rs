use crate::core::track::Track;
use crate::core::Core;
use crate::daemon::{ClientSignal, DaemonClient, DaemonEvent, PlayerStatus, RpcRequest};
use crate::playback::{PlaybackCommand, PlaybackHandle, RepeatMode};
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// How long to wait before trying again when the daemon can't be reached.
const RECONNECT_DELAY: Duration = Duration::from_millis(500);

/// Everything the proxy thread reacts to, merged into one channel so it never polls.
enum Input {
    Command(PlaybackCommand),
    /// From the connection with this generation number.
    Event(u64, DaemonEvent),
    Closed(u64),
    /// The UI dropped its command sender.
    Quit,
}

/// Forwards daemon state to the UI's channels, sending only what changed.
struct StatusApplier {
    core: Core,
    position: Arc<Mutex<Option<(u64, u64, bool)>>>,
    autoplay_tx: Sender<bool>,
    repeat_tx: Sender<RepeatMode>,
    shuffle_tx: Sender<bool>,
    volume_tx: Sender<f32>,
    devices_tx: Sender<Vec<(String, bool)>>,
    msg_tx: Sender<String>,
    last_autoplay: Option<bool>,
    last_repeat: Option<RepeatMode>,
    last_shuffle: Option<bool>,
    last_volume: Option<f32>,
    last_devices: Option<Vec<(String, bool)>>,
    last_playback_message: Option<String>,
    last_track_state: Option<(Option<String>, Vec<String>)>,
}

impl StatusApplier {
    fn apply(&mut self, status: &PlayerStatus) {
        let track_state = (
            status.current.as_ref().map(|track| track.id.clone()),
            status
                .queue
                .iter()
                .map(|track| track.id.clone())
                .collect::<Vec<_>>(),
        );
        if self.last_track_state.as_ref() != Some(&track_state) {
            sync_core_from_status(&self.core, status);
            self.last_track_state = Some(track_state);
        }
        *self.position.lock().unwrap() = Some((
            status.position_secs,
            status.duration_secs,
            status.is_playing,
        ));

        if self.last_autoplay != Some(status.autoplay) {
            self.last_autoplay = Some(status.autoplay);
            let _ = self.autoplay_tx.send(status.autoplay);
        }
        if self.last_repeat != Some(status.repeat_mode) {
            self.last_repeat = Some(status.repeat_mode);
            let _ = self.repeat_tx.send(status.repeat_mode);
        }
        if self.last_shuffle != Some(status.shuffle_on) {
            self.last_shuffle = Some(status.shuffle_on);
            let _ = self.shuffle_tx.send(status.shuffle_on);
        }
        if self.last_volume != Some(status.volume) {
            self.last_volume = Some(status.volume);
            let _ = self.volume_tx.send(status.volume);
        }
        if self.last_devices.as_ref() != Some(&status.devices) {
            self.last_devices = Some(status.devices.clone());
            let _ = self.devices_tx.send(status.devices.clone());
        }
        if self.last_playback_message != status.playback_message {
            self.last_playback_message = status.playback_message.clone();
            if let Some(message) = status.playback_message.as_ref() {
                let _ = self.msg_tx.send(message.clone());
            }
        }
    }
}

/// The subscriber's copy of the daemon state, kept up to date from events.
#[derive(Default)]
struct Mirror {
    status: Option<PlayerStatus>,
    /// Every track the daemon has sent that is still current or queued.
    known: HashMap<String, Track>,
}

impl Mirror {
    /// Applies one event. Returns false if the view can't be rebuilt from it (a queued id
    /// we never received), in which case the caller should fetch a full status.
    fn apply(&mut self, event: DaemonEvent) -> bool {
        if let DaemonEvent::Snapshot { status } = event {
            self.reset(*status);
            return true;
        }
        let Some(status) = self.status.as_mut() else {
            return true; // nothing to update until the snapshot arrives
        };
        match event {
            DaemonEvent::Snapshot { .. } => unreachable!(),
            DaemonEvent::Track { current } => {
                if let Some(track) = &current {
                    self.known.insert(track.id.clone(), track.clone());
                }
                status.current = current;
            }
            DaemonEvent::Position {
                position_secs,
                duration_secs,
                is_playing,
            } => {
                status.position_secs = position_secs;
                status.duration_secs = duration_secs;
                status.is_playing = is_playing;
            }
            DaemonEvent::Queue { ids, added } => {
                for track in added {
                    self.known.insert(track.id.clone(), track);
                }
                let mut queue = Vec::with_capacity(ids.len());
                for id in &ids {
                    match self.known.get(id) {
                        Some(track) => queue.push(track.clone()),
                        None => return false,
                    }
                }
                status.queue = queue;
                let keep: std::collections::HashSet<&String> = ids
                    .iter()
                    .chain(status.current.iter().map(|t| &t.id))
                    .collect();
                self.known.retain(|id, _| keep.contains(id));
            }
            DaemonEvent::Settings { settings } => {
                status.autoplay = settings.autoplay;
                status.repeat_mode = settings.repeat_mode;
                status.shuffle_on = settings.shuffle_on;
                status.volume = settings.volume;
                status.sleep_remaining_secs = settings.sleep_remaining_secs;
                status.lyrics_cached = settings.lyrics_cached;
            }
            DaemonEvent::Devices { devices } => status.devices = devices,
            DaemonEvent::Message { text } => status.playback_message = text,
        }
        true
    }

    fn reset(&mut self, status: PlayerStatus) {
        self.known = status
            .current
            .iter()
            .chain(status.queue.iter())
            .map(|t| (t.id.clone(), t.clone()))
            .collect();
        self.status = Some(status);
    }
}

/// Opens a subscribed connection whose signals land in `input` tagged with `generation`.
fn connect_subscribed(input: &Sender<Input>, generation: u64) -> Result<DaemonClient> {
    let input = input.clone();
    let client = DaemonClient::connect(move |signal| {
        let _ = input.send(match signal {
            ClientSignal::Event(event) => Input::Event(generation, event),
            ClientSignal::Closed => Input::Closed(generation),
        });
    })?;
    client.request(&RpcRequest::Subscribe)?;
    Ok(client)
}

/// Mirrors the daemon into a local [`PlaybackHandle`] for the TUI. One persistent
/// connection carries the UI's commands and the daemon's pushed events; nothing polls.
pub fn start_daemon_playback_proxy(core: Core) -> PlaybackHandle {
    let (tx, rx): (Sender<PlaybackCommand>, Receiver<PlaybackCommand>) = mpsc::channel();
    let position = Arc::new(Mutex::new(None));

    let (autoplay_tx, autoplay_rx): (Sender<bool>, Receiver<bool>) = mpsc::channel();
    let (repeat_tx, repeat_rx): (Sender<RepeatMode>, Receiver<RepeatMode>) = mpsc::channel();
    let (shuffle_tx, shuffle_rx): (Sender<bool>, Receiver<bool>) = mpsc::channel();
    let (volume_tx, volume_rx): (Sender<f32>, Receiver<f32>) = mpsc::channel();
    let (visualizer_tx, visualizer_rx): (Sender<Vec<f32>>, Receiver<Vec<f32>>) = mpsc::channel();
    let (devices_tx, devices_rx): (Sender<Vec<(String, bool)>>, Receiver<Vec<(String, bool)>>) =
        mpsc::channel();
    let (msg_tx, msg_rx): (Sender<String>, Receiver<String>) = mpsc::channel();

    let (input_tx, input_rx) = mpsc::channel::<Input>();
    {
        let input_tx = input_tx.clone();
        thread::spawn(move || {
            for cmd in rx {
                if input_tx.send(Input::Command(cmd)).is_err() {
                    return;
                }
            }
            let _ = input_tx.send(Input::Quit);
        });
    }

    let mut applier = StatusApplier {
        core: core.clone(),
        position: Arc::clone(&position),
        autoplay_tx,
        repeat_tx,
        shuffle_tx,
        volume_tx,
        devices_tx,
        msg_tx: msg_tx.clone(),
        last_autoplay: None,
        last_repeat: None,
        last_shuffle: None,
        last_volume: None,
        last_devices: None,
        last_playback_message: None,
        last_track_state: None,
    };

    thread::spawn(move || {
        let mut client: Option<DaemonClient> = None;
        let mut generation = 0u64;
        let mut mirror = Mirror::default();
        let mut retry_at = Instant::now();

        loop {
            if client.is_none() && Instant::now() >= retry_at {
                generation += 1;
                match connect_subscribed(&input_tx, generation) {
                    Ok(c) => client = Some(c),
                    // daemon may be restarting; try again shortly
                    Err(_) => retry_at = Instant::now() + RECONNECT_DELAY,
                }
            }
            let input = if client.is_some() {
                input_rx
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
            } else {
                input_rx.recv_timeout(retry_at.saturating_duration_since(Instant::now()))
            };

            match input {
                Ok(Input::Command(cmd)) => {
                    let result = match &client {
                        Some(c) => handle_command(&core, c, cmd, applier.last_autoplay, &msg_tx),
                        None => Err(anyhow!("Daemon is not reachable, reconnecting...")),
                    };
                    if let Err(err) = result {
                        let _ = msg_tx.send(err.to_string());
                    }
                }
                Ok(Input::Event(gen, event)) if gen == generation => {
                    if !mirror.apply(event) {
                        // a queue entry we never got: rare, resync with one full status
                        if let Some(status) = client
                            .as_ref()
                            .and_then(|c| c.request(&RpcRequest::Status).ok())
                            .and_then(|r| r.status)
                        {
                            mirror.reset(status);
                        }
                    }
                    if let Some(status) = mirror.status.as_ref() {
                        applier.apply(status);
                    }
                }
                Ok(Input::Closed(gen)) if gen == generation => {
                    client = None;
                    mirror = Mirror::default();
                    retry_at = Instant::now() + RECONNECT_DELAY;
                }
                Ok(Input::Event(..)) | Ok(Input::Closed(_)) => {} // from an old connection
                Ok(Input::Quit) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }

        // Avoid unused-channel warnings if compiler ever gets smarter.
        drop(visualizer_tx);
    });

    PlaybackHandle {
        tx,
        position_rx: position,
        devices_rx,
        autoplay_rx,
        repeat_rx,
        shuffle_rx,
        volume_rx,
        visualizer_rx,
        msg_rx,
    }
}

fn handle_command(
    core: &Core,
    client: &DaemonClient,
    cmd: PlaybackCommand,
    last_autoplay: Option<bool>,
    msg_tx: &Sender<String>,
) -> Result<()> {
    let request = match cmd {
        PlaybackCommand::Pause => Some(RpcRequest::Pause),
        PlaybackCommand::Resume => Some(RpcRequest::Resume),
        PlaybackCommand::Stop => Some(RpcRequest::Stop),
        PlaybackCommand::Next => Some(RpcRequest::Next),
        PlaybackCommand::Prev => Some(RpcRequest::Prev),
        PlaybackCommand::VolumeUp => Some(RpcRequest::VolumeUp),
        PlaybackCommand::VolumeDown => Some(RpcRequest::VolumeDown),
        PlaybackCommand::TogglePause => Some(RpcRequest::TogglePause),
        PlaybackCommand::ToggleMute => Some(RpcRequest::ToggleMute),
        PlaybackCommand::ToggleRepeat => Some(RpcRequest::ToggleRepeat),
        PlaybackCommand::ToggleShuffle => Some(RpcRequest::ToggleShuffle),
        PlaybackCommand::ToggleVisualizer => Some(RpcRequest::ToggleVisualizer),
        PlaybackCommand::SkipForward(secs) => Some(RpcRequest::SkipForward { secs }),
        PlaybackCommand::SkipBackward(secs) => Some(RpcRequest::SkipBackward { secs }),
        PlaybackCommand::ClearQueue => Some(RpcRequest::ClearQueue),
        PlaybackCommand::SetAutoplay(enabled) => Some(RpcRequest::SetAutoplay { enabled }),
        PlaybackCommand::ToggleAutoplay => Some(RpcRequest::SetAutoplay {
            enabled: !last_autoplay.unwrap_or(false),
        }),
        PlaybackCommand::ListDevices => Some(RpcRequest::ListDevices),
        PlaybackCommand::SwitchDevice(name) => Some(RpcRequest::SwitchDevice { name }),
        PlaybackCommand::PlayNow(id) | PlaybackCommand::PlayTrack(id) => {
            let track = core
                .track(&id)
                .ok_or_else(|| anyhow!("Track not found: {id}"))?;
            Some(RpcRequest::PlayTrack { track })
        }
        PlaybackCommand::PlayCollection {
            ids, start_index, ..
        } => {
            let tracks = ordered_tracks(core, &ids, start_index)?;
            Some(RpcRequest::PlayTracks { tracks })
        }
        PlaybackCommand::Enqueue(id) => {
            let track = core
                .track(&id)
                .ok_or_else(|| anyhow!("Track not found: {id}"))?;
            Some(RpcRequest::EnqueueTrack { track })
        }
        PlaybackCommand::EnqueueMany(ids) => {
            let tracks = ids
                .iter()
                .map(|id| {
                    core.track(id)
                        .ok_or_else(|| anyhow!("Track not found: {id}"))
                })
                .collect::<Result<Vec<_>>>()?;
            Some(RpcRequest::EnqueueTracks { tracks })
        }
        PlaybackCommand::Quit => Some(RpcRequest::Shutdown),
        PlaybackCommand::PrefetchTrack(_) => None,
        _ => None,
    };

    let Some(request) = request else {
        return Ok(());
    };

    // state changes come back as events; only the message matters here
    let response = client.request(&request)?;
    if !response.message.trim().is_empty() && response.message != "status" {
        let _ = msg_tx.send(response.message);
    }
    Ok(())
}

fn ordered_tracks(core: &Core, ids: &[String], start_index: usize) -> Result<Vec<Track>> {
    if ids.is_empty() {
        return Err(anyhow!("Track list is empty"));
    }
    if start_index >= ids.len() {
        return Err(anyhow!("Start index is out of range"));
    }

    let mut ordered = Vec::with_capacity(ids.len());
    ordered.extend(ids[start_index..].iter().cloned());
    ordered.extend(ids[..start_index].iter().cloned());

    ordered
        .into_iter()
        .map(|id| {
            core.track(&id)
                .ok_or_else(|| anyhow!("Track not found: {id}"))
        })
        .collect::<Result<Vec<_>>>()
}

fn sync_core_from_status(core: &Core, status: &crate::daemon::PlayerStatus) {
    let mut tracks = Vec::with_capacity(status.queue.len() + 1);
    if let Some(track) = status.current.as_ref() {
        tracks.push(track.clone());
        core.set_cur(Some(track.id.clone()));
    } else {
        core.set_cur(None);
    }
    tracks.extend(status.queue.iter().cloned());
    core.put_tracks(tracks);
    core.set_queue(status.queue.iter().map(|track| track.id.clone()).collect());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::PlayerSettings;
    use std::path::PathBuf;

    fn track(id: &str) -> Track {
        Track::new_local(
            id.into(),
            PathBuf::from(format!("{id}.mp3")),
            id.into(),
            None,
            Some(30),
        )
    }

    fn status(current: Option<&str>, queue: &[&str]) -> PlayerStatus {
        PlayerStatus {
            current: current.map(track),
            queue: queue.iter().map(|id| track(id)).collect(),
            autoplay: false,
            repeat_mode: RepeatMode::Off,
            shuffle_on: false,
            volume: 1.0,
            devices: Vec::new(),
            position_secs: 0,
            duration_secs: 30,
            is_playing: true,
            sleep_remaining_secs: None,
            lyrics_cached: false,
            playback_message: None,
        }
    }

    fn ids(status: &PlayerStatus) -> (Option<String>, Vec<String>) {
        (
            status.current.as_ref().map(|t| t.id.clone()),
            status.queue.iter().map(|t| t.id.clone()).collect(),
        )
    }

    #[test]
    fn events_before_the_snapshot_are_ignored() {
        let mut mirror = Mirror::default();
        assert!(mirror.apply(DaemonEvent::Message {
            text: Some("hi".into())
        }));
        assert!(mirror.status.is_none());
    }

    #[test]
    fn next_is_rebuilt_from_an_id_only_queue_diff() {
        let mut mirror = Mirror::default();
        mirror.apply(DaemonEvent::Snapshot {
            status: Box::new(status(Some("a"), &["b", "c"])),
        });
        mirror.apply(DaemonEvent::Track {
            current: Some(track("b")),
        });
        assert!(mirror.apply(DaemonEvent::Queue {
            ids: vec!["c".into()],
            added: vec![]
        }));
        let s = mirror.status.as_ref().unwrap();
        assert_eq!(ids(s), (Some("b".into()), vec!["c".into()]));
        assert_eq!(s.queue[0].title, "c");
    }

    #[test]
    fn added_tracks_fill_the_queue_and_unknown_ids_ask_for_a_resync() {
        let mut mirror = Mirror::default();
        mirror.apply(DaemonEvent::Snapshot {
            status: Box::new(status(None, &[])),
        });
        assert!(mirror.apply(DaemonEvent::Queue {
            ids: vec!["x".into(), "y".into()],
            added: vec![track("x"), track("y")],
        }));
        assert_eq!(ids(mirror.status.as_ref().unwrap()).1, ["x", "y"]);
        assert!(!mirror.apply(DaemonEvent::Queue {
            ids: vec!["z".into()],
            added: vec![]
        }));
    }

    #[test]
    fn known_tracks_are_pruned_to_current_and_queue() {
        let mut mirror = Mirror::default();
        mirror.apply(DaemonEvent::Snapshot {
            status: Box::new(status(Some("a"), &["b", "c"])),
        });
        mirror.apply(DaemonEvent::Queue {
            ids: vec!["c".into()],
            added: vec![],
        });
        let mut known: Vec<_> = mirror.known.keys().cloned().collect();
        known.sort();
        assert_eq!(known, ["a", "c"]);
    }

    #[test]
    fn position_settings_and_message_update_the_mirror() {
        let mut mirror = Mirror::default();
        mirror.apply(DaemonEvent::Snapshot {
            status: Box::new(status(Some("a"), &[])),
        });
        mirror.apply(DaemonEvent::Position {
            position_secs: 12,
            duration_secs: 30,
            is_playing: false,
        });
        mirror.apply(DaemonEvent::Settings {
            settings: PlayerSettings {
                autoplay: true,
                repeat_mode: RepeatMode::Off,
                shuffle_on: true,
                volume: 0.25,
                sleep_remaining_secs: Some(60),
                lyrics_cached: true,
            },
        });
        mirror.apply(DaemonEvent::Message {
            text: Some("Playback started".into()),
        });
        let s = mirror.status.as_ref().unwrap();
        assert_eq!((s.position_secs, s.is_playing), (12, false));
        assert!(s.autoplay && s.shuffle_on && s.lyrics_cached);
        assert_eq!((s.volume, s.sleep_remaining_secs), (0.25, Some(60)));
        assert_eq!(s.playback_message.as_deref(), Some("Playback started"));
    }
}
