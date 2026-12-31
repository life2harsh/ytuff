//! The background daemon and its IPC protocol (v2). See `daemon_protocol.md` next to
//! this file for the wire format.

use crate::appdata::{AppConfig, AppPaths};
use crate::core::track::Track;
use crate::core::Core;
use crate::ipc::{self, Endpoint, Hello, HelloReply, SharedStream, PROTOCOL_VERSION};
use crate::lyrics::{LyricsClient, LyricsDoc};
use crate::playback::{self, PlaybackCommand, RepeatMode};
use crate::sources::soundcloud::{Ql, SoundCloudClient};
use anyhow::{anyhow, Context, Result};
use interprocess::local_socket::{prelude::*, Stream};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const RPC_IO_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the daemon checks its own state for changes to push to subscribers.
const WATCH_INTERVAL: Duration = Duration::from_millis(40);
/// The v1 daemon's TCP address, only used to stop a pre-upgrade daemon.
const LEGACY_TCP_ADDR: &str = "127.0.0.1:38185";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RpcRequest {
    Ping,
    Status,
    PlayTrack {
        track: Track,
    },
    PlayTracks {
        tracks: Vec<Track>,
    },
    EnqueueTrack {
        track: Track,
    },
    EnqueueTracks {
        tracks: Vec<Track>,
    },
    Pause,
    Resume,
    Stop,
    Next,
    Prev,
    VolumeUp,
    VolumeDown,
    ToggleMute,
    TogglePause,
    ToggleRepeat,
    ToggleShuffle,
    ToggleVisualizer,
    SkipForward {
        secs: u64,
    },
    SkipBackward {
        secs: u64,
    },
    ListDevices,
    SwitchDevice {
        name: String,
    },
    ClearQueue,
    SetAutoplay {
        enabled: bool,
    },
    SetSleep {
        minutes: Option<u64>,
    },
    Lyrics {
        cached: bool,
    },
    ReloadAuth,
    Shutdown,
    /// Start receiving [`DaemonEvent`]s on this connection, beginning with a snapshot.
    Subscribe,
    /// Request counters (the message is a JSON object), e.g. to check nothing polls.
    Stats,
}

/// Client to daemon: a request with an id the response will echo.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientFrame {
    pub id: u64,
    pub request: RpcRequest,
}

/// Daemon to client.
// short-lived messages sent once through a channel; boxing them buys nothing
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerFrame {
    Response { id: u64, response: RpcResponse },
    Event { event: DaemonEvent },
}

/// Pushed to subscribed connections whenever the matching part of the state changes.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DaemonEvent {
    /// Full state, sent once right after `Subscribe`.
    Snapshot {
        status: Box<PlayerStatus>,
    },
    /// The current track changed.
    Track {
        current: Option<Track>,
    },
    /// Playback position, duration or play/pause changed (about once a second while playing).
    Position {
        position_secs: u64,
        duration_secs: u64,
        is_playing: bool,
    },
    /// The queue changed: the new order as ids, plus full tracks only for ids the
    /// subscriber hasn't been sent before.
    Queue {
        ids: Vec<String>,
        added: Vec<Track>,
    },
    Settings {
        settings: PlayerSettings,
    },
    Devices {
        devices: Vec<(String, bool)>,
    },
    /// The playback message changed (`None` = cleared).
    Message {
        text: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlayerSettings {
    pub autoplay: bool,
    pub repeat_mode: RepeatMode,
    pub shuffle_on: bool,
    pub volume: f32,
    pub sleep_remaining_secs: Option<u64>,
    pub lyrics_cached: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RpcResponse {
    pub ok: bool,
    pub message: String,
    pub status: Option<PlayerStatus>,
    pub lyrics: Option<LyricsDoc>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlayerStatus {
    pub current: Option<Track>,
    pub queue: Vec<Track>,
    pub autoplay: bool,
    pub repeat_mode: RepeatMode,
    pub shuffle_on: bool,
    pub volume: f32,
    pub devices: Vec<(String, bool)>,
    pub position_secs: u64,
    pub duration_secs: u64,
    pub is_playing: bool,
    pub sleep_remaining_secs: Option<u64>,
    pub lyrics_cached: bool,
    #[serde(default)]
    pub playback_message: Option<String>,
}

struct SharedState {
    paths: AppPaths,
    core: Core,
    sc: Arc<SoundCloudClient>,
    pb_tx: Sender<PlaybackCommand>,
    position: Arc<Mutex<Option<(u64, u64, bool)>>>,
    repeat_mode: Arc<Mutex<RepeatMode>>,
    shuffle_on: Arc<Mutex<bool>>,
    volume: Arc<Mutex<f32>>,
    devices: Arc<Mutex<Vec<(String, bool)>>>,
    cfg: Arc<Mutex<AppConfig>>,
    auth_reload: Mutex<()>,
    lyrics: LyricsClient,
    current_lyrics: Arc<Mutex<Option<LyricsDoc>>>,
    playback_message: Arc<Mutex<Option<String>>>,
    sleep_deadline: Arc<Mutex<Option<Instant>>>,
    shutdown: Arc<AtomicBool>,
    /// Tells `run_daemon` to return (`Ok`), or that accepting failed.
    exit_tx: Sender<Result<()>>,
    hub: Mutex<EventHub>,
    stats: DaemonStats,
    endpoint: Endpoint,
    token: String,
}

/// Subscribed connections and the state they were last told about.
#[derive(Default)]
struct EventHub {
    subscribers: Vec<(u64, Sender<ServerFrame>)>,
    last: Option<Watched>,
}

#[derive(Default)]
struct DaemonStats {
    connections: AtomicU64,
    requests: AtomicU64,
    status_requests: AtomicU64,
    events_sent: AtomicU64,
}

/// The parts of the state subscribers are told about, cheap to compare.
#[derive(Clone, Debug, PartialEq)]
struct Watched {
    current_id: Option<String>,
    queue_ids: Vec<String>,
    position: (u64, u64, bool),
    settings: PlayerSettings,
    devices: Vec<(String, bool)>,
    message: Option<String>,
}

pub fn run_daemon(paths: AppPaths, config: AppConfig) -> Result<()> {
    let cfg = Arc::new(Mutex::new(config));
    let sc = Arc::new(make_client(&cfg.lock().unwrap())?);
    let core = Core::new();
    core.set_sc(true);

    let cfg_guard = cfg.lock().unwrap();
    let downloads = cfg_guard.effective_downloads_dir(&paths);
    if downloads.exists() {
        if let Some(path_str) = downloads.to_str() {
            let _ = core.add_scan_path(path_str);
        }
    }
    let scan_paths = cfg_guard.scan_paths.clone();
    drop(cfg_guard);

    match crate::library_cache::scan_paths_cached(&paths, &scan_paths) {
        Ok(tracks) => {
            core.put_tracks(tracks);
            *core.scan_paths.lock().unwrap() = scan_paths
                .into_iter()
                .filter(|path| path.exists() && path.is_dir())
                .collect();
        }
        Err(_) => {
            for path in &scan_paths {
                if let Some(path_str) = path.to_str() {
                    let _ = core.add_scan_path(path_str);
                }
            }
        }
    }

    let pb = playback::start_audio_thread(core.clone(), sc.clone(), cfg.lock().unwrap().autoplay);
    let repeat_mode = Arc::new(Mutex::new(RepeatMode::Off));
    let shuffle_on = Arc::new(Mutex::new(false));
    let volume = Arc::new(Mutex::new(1.0f32));
    let devices = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
    let playback_message = Arc::new(Mutex::new(None::<String>));

    let endpoint = Endpoint::current()?;
    let ipc::Claim {
        listener,
        token,
        lock,
    } = endpoint.claim()?;
    let (exit_tx, exit_rx) = mpsc::channel();

    let state = SharedState {
        paths: paths.clone(),
        core,
        sc,
        pb_tx: pb.tx.clone(),
        position: pb.position_rx.clone(),
        repeat_mode: repeat_mode.clone(),
        shuffle_on: shuffle_on.clone(),
        volume: volume.clone(),
        devices: devices.clone(),
        cfg: cfg.clone(),
        auth_reload: Mutex::new(()),
        lyrics: LyricsClient::new(paths.clone()),
        current_lyrics: Arc::new(Mutex::new(None)),
        playback_message,
        sleep_deadline: Arc::new(Mutex::new(None)),
        shutdown: Arc::new(AtomicBool::new(false)),
        exit_tx,
        hub: Mutex::new(EventHub::default()),
        stats: DaemonStats::default(),
        endpoint,
        token,
    };
    let state = Arc::new(state);

    start_playback_state_monitor(
        state.clone(),
        pb.repeat_rx,
        pb.shuffle_rx,
        pb.volume_rx,
        pb.devices_rx,
        pb.msg_rx,
    );
    state.pb_tx.send(PlaybackCommand::ListDevices).ok();
    start_runtime_monitor(state.clone());
    start_event_watcher(state.clone());

    // accept blocks, so a client is served the moment it connects; the thread ends with
    // the process
    let accept_state = state.clone();
    thread::spawn(move || {
        for id in 1u64.. {
            let state = accept_state.clone();
            match listener.accept() {
                Ok(stream) => {
                    thread::spawn(move || {
                        let _ = handle_connection(stream, id, &state);
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => {
                    let _ = state.exit_tx.send(Err(err.into()));
                    break;
                }
            }
        }
    });

    let result = exit_rx.recv().unwrap_or(Ok(()));
    state.shutdown.store(true, Ordering::Relaxed);
    state.endpoint.release(lock);
    result
}

/// One-shot request, used by the CLI: connect, authenticate, send one request, read its
/// response, disconnect. Fails if the daemon isn't running or doesn't answer in time.
pub fn send_request(request: &RpcRequest) -> Result<RpcResponse> {
    let request = request.clone();
    accepted(bounded(move || {
        exchange(Endpoint::current()?.connect()?, request)
    })?)
}

/// Like [`send_request`], but starts the daemon first if it isn't running.
pub fn send_request_to_daemon(paths: &AppPaths, request: &RpcRequest) -> Result<RpcResponse> {
    let conn = connect_or_start(paths)?;
    let request = request.clone();
    accepted(bounded(move || exchange(conn, request))?)
}

/// Runs `work` with a time limit: the pipe/socket API has no read timeout.
fn bounded<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(work());
    });
    rx.recv_timeout(RPC_IO_TIMEOUT)
        .map_err(|_| anyhow!("Daemon did not answer within {}s", RPC_IO_TIMEOUT.as_secs()))?
}

fn accepted(response: RpcResponse) -> Result<RpcResponse> {
    if response.ok {
        Ok(response)
    } else {
        Err(anyhow!(response.message))
    }
}

fn exchange(mut conn: ipc::Connection, request: RpcRequest) -> Result<RpcResponse> {
    ipc::write_frame(&mut conn.writer, &ClientFrame { id: 1, request })?;
    loop {
        match ipc::read_frame::<_, ServerFrame>(&mut conn.reader)? {
            Some(ServerFrame::Response { id: 1, response }) => return Ok(response),
            Some(_) => continue,
            None => {
                return Err(anyhow!(
                    "Daemon closed the connection without sending a response"
                ))
            }
        }
    }
}

/// A persistent, authenticated connection: requests from any thread, events and the
/// connection closing delivered to `on_signal` from a reader thread.
pub struct DaemonClient {
    writer: Mutex<SharedStream>,
    pending: Arc<Mutex<HashMap<u64, Sender<RpcResponse>>>>,
    next_id: AtomicU64,
}

/// What a [`DaemonClient`]'s reader thread reports.
#[allow(clippy::large_enum_variant)] // handed over once, never stored
pub enum ClientSignal {
    Event(DaemonEvent),
    /// The daemon went away; the client must reconnect.
    Closed,
}

impl DaemonClient {
    pub fn connect(on_signal: impl Fn(ClientSignal) + Send + 'static) -> Result<Self> {
        let conn = Endpoint::current()?.connect()?;
        let pending: Arc<Mutex<HashMap<u64, Sender<RpcResponse>>>> = Arc::default();
        let pending_bg = pending.clone();
        let mut reader = conn.reader;
        thread::spawn(move || {
            while let Ok(Some(frame)) = ipc::read_frame::<_, ServerFrame>(&mut reader) {
                match frame {
                    ServerFrame::Response { id, response } => {
                        if let Some(tx) = pending_bg.lock().unwrap().remove(&id) {
                            let _ = tx.send(response);
                        }
                    }
                    ServerFrame::Event { event } => on_signal(ClientSignal::Event(event)),
                }
            }
            pending_bg.lock().unwrap().clear(); // wakes any waiting request with an error
            on_signal(ClientSignal::Closed);
        });
        Ok(Self {
            writer: Mutex::new(conn.writer),
            pending,
            next_id: AtomicU64::new(1),
        })
    }

    pub fn request(&self, request: &RpcRequest) -> Result<RpcResponse> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let sent = ipc::write_frame(
            &mut *self.writer.lock().unwrap(),
            &ClientFrame {
                id,
                request: request.clone(),
            },
        );
        if let Err(err) = sent {
            self.pending.lock().unwrap().remove(&id);
            return Err(err);
        }
        let response = rx.recv_timeout(RPC_IO_TIMEOUT).map_err(|_| {
            self.pending.lock().unwrap().remove(&id);
            anyhow!("Daemon disconnected or did not answer")
        })?;
        if response.ok {
            Ok(response)
        } else {
            Err(anyhow!(response.message))
        }
    }
}

pub fn ensure_daemon(paths: &AppPaths) -> Result<()> {
    connect_or_start(paths).map(|_| ())
}

/// An authenticated connection to the daemon, starting it if nothing is listening.
fn connect_or_start(_paths: &AppPaths) -> Result<ipc::Connection> {
    let connect = || bounded(|| Endpoint::current()?.connect());

    // something that listens but can't be used may just be a daemon on its way out
    let give_up = Instant::now() + Duration::from_secs(2);
    loop {
        match connect() {
            Ok(conn) => return Ok(conn),
            Err(err) if ipc::is_not_running(&err) => break,
            Err(err) if Instant::now() >= give_up => {
                return Err(err.context("A daemon is running but can't be used"))
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
    spawn_daemon()?;

    let mut last_error = None;
    for _ in 0..30 {
        thread::sleep(Duration::from_millis(150));
        match connect() {
            Ok(conn) => return Ok(conn),
            Err(err) => last_error = Some(err),
        }
    }
    let err = last_error.unwrap_or_else(|| anyhow!("no connection attempt was made"));
    Err(err.context("Daemon did not become ready in time"))
}

fn spawn_daemon() -> Result<()> {
    stop_legacy_tcp_daemon();

    let exe = std::env::current_exe().context("Could not resolve current executable")?;
    let mut cmd = Command::new(exe);
    cmd.arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd.spawn().context("Could not spawn daemon")?;
    Ok(())
}

/// A daemon from before the v2 protocol still listens on TCP and would keep playing
/// next to the new one. Ask it to quit (best effort, at most a fraction of a second).
fn stop_legacy_tcp_daemon() {
    use std::net::{SocketAddr, TcpStream};
    let Ok(addr) = LEGACY_TCP_ADDR.parse::<SocketAddr>() else {
        return;
    };
    if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
        let _ = stream.write_all(b"{\"kind\":\"shutdown\"}\n");
        thread::sleep(Duration::from_millis(300));
    }
}

/// Asks the daemon to quit and waits until nothing listens on the endpoint any more.
/// A daemon that refuses us or can't be used is an error, not "stopped".
pub fn shutdown_and_wait(timeout: Duration) -> Result<()> {
    let (refused, timeout) = match send_request(&RpcRequest::Shutdown) {
        Ok(_) => (None, timeout),
        Err(err) if ipc::is_not_running(&err) => return Ok(()),
        // unless it is already on its way out
        Err(err) => (Some(err), timeout.min(Duration::from_secs(1))),
    };

    let endpoint = Endpoint::current()?;
    let deadline = Instant::now() + timeout;
    loop {
        if matches!(endpoint.connect_raw(), Err(err) if ipc::is_not_running(&err)) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(refused.unwrap_or_else(|| anyhow!("Daemon did not stop in time")));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Where the daemon listens, for status output.
pub fn endpoint_description() -> String {
    Endpoint::current()
        .map(|e| e.describe())
        .unwrap_or_else(|err| format!("unavailable ({err})"))
}

fn handle_connection(stream: Stream, conn_id: u64, state: &Arc<SharedState>) -> Result<()> {
    state.endpoint.check_peer(&stream)?;
    let mut send = SharedStream::new(stream);
    let mut reader = BufReader::new(send.clone());

    let hello = ipc::read_frame::<_, Hello>(&mut reader).ok().flatten();
    let refusal = match &hello {
        None => Some("expected a hello frame".to_string()),
        Some(h) if h.version != PROTOCOL_VERSION => Some(format!(
            "unsupported protocol version {} (daemon speaks {})",
            h.version, PROTOCOL_VERSION
        )),
        Some(h) if !ipc::tokens_match(&state.token, &h.token) => Some("bad token".to_string()),
        Some(_) => None,
    };
    ipc::write_frame(
        &mut send,
        &HelloReply {
            ok: refusal.is_none(),
            version: PROTOCOL_VERSION,
            message: refusal.clone().unwrap_or_else(|| "welcome".to_string()),
        },
    )?;
    if let Some(reason) = refusal {
        return Err(anyhow!("refused connection: {reason}"));
    }
    state.stats.connections.fetch_add(1, Ordering::Relaxed);

    // one writer thread per connection, fed by responses and (once subscribed) events
    let (tx, rx) = mpsc::channel::<ServerFrame>();
    let writer = thread::spawn(move || {
        for frame in rx {
            if ipc::write_frame(&mut send, &frame).is_err() {
                break;
            }
        }
    });

    let mut shutdown = false;
    while let Ok(Some(frame)) = ipc::read_frame::<_, ClientFrame>(&mut reader) {
        shutdown = matches!(frame.request, RpcRequest::Shutdown);
        let subscribe = matches!(frame.request, RpcRequest::Subscribe);
        let response = respond(frame.request, state);
        if tx
            .send(ServerFrame::Response {
                id: frame.id,
                response,
            })
            .is_err()
        {
            break;
        }
        if shutdown {
            break;
        }
        if subscribe {
            subscribe_connection(state, conn_id, tx.clone());
        } else {
            publish_changes(state);
        }
    }

    state
        .hub
        .lock()
        .unwrap()
        .subscribers
        .retain(|(id, _)| *id != conn_id);
    drop(tx);
    if shutdown {
        // exit once the answer is out, but don't let a client that never reads it stop us
        let exit_tx = state.exit_tx.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(1));
            let _ = exit_tx.send(Ok(()));
        });
    }
    let _ = writer.join();
    if shutdown {
        let _ = state.exit_tx.send(Ok(()));
    }
    Ok(())
}

fn respond(request: RpcRequest, state: &Arc<SharedState>) -> RpcResponse {
    state.stats.requests.fetch_add(1, Ordering::Relaxed);
    let wants_status = matches!(request, RpcRequest::Status);
    if wants_status {
        state.stats.status_requests.fetch_add(1, Ordering::Relaxed);
    }
    let result = apply_request(request.clone(), state);
    let ok = result.is_ok();
    let message = match result {
        Ok(message) => message,
        Err(err) => err.to_string(),
    };
    let lyrics = if matches!(request, RpcRequest::Lyrics { .. }) {
        apply_lyrics_request(&request, state).ok().flatten()
    } else {
        None
    };
    RpcResponse {
        ok,
        message,
        // only Status carries the full state now; subscribers get it as events
        status: wants_status.then(|| status_snapshot(state)),
        lyrics,
    }
}

/// Registers a connection for events. Existing subscribers are brought up to date first,
/// so everyone's view (and the queue diff baseline) matches the snapshot sent here.
fn subscribe_connection(state: &Arc<SharedState>, conn_id: u64, tx: Sender<ServerFrame>) {
    let status = status_snapshot(state);
    let watched = Watched::from_status(&status);
    let mut hub = state.hub.lock().unwrap();
    let known: HashMap<&str, &Track> = status
        .current
        .iter()
        .chain(status.queue.iter())
        .map(|t| (t.id.as_str(), t))
        .collect();
    let events = diff_events(hub.last.as_ref(), &watched, |id| {
        known.get(id).map(|t| (*t).clone())
    });
    broadcast(&mut hub, &state.stats, events);
    hub.last = Some(watched);
    if tx
        .send(ServerFrame::Event {
            event: DaemonEvent::Snapshot {
                status: Box::new(status),
            },
        })
        .is_ok()
    {
        state.stats.events_sent.fetch_add(1, Ordering::Relaxed);
        hub.subscribers.push((conn_id, tx));
    }
}

fn broadcast(hub: &mut EventHub, stats: &DaemonStats, events: Vec<DaemonEvent>) {
    if events.is_empty() {
        return;
    }
    hub.subscribers.retain(|(_, tx)| {
        events.iter().all(|event| {
            tx.send(ServerFrame::Event {
                event: event.clone(),
            })
            .is_ok()
        })
    });
    stats.events_sent.fetch_add(
        (events.len() * hub.subscribers.len()) as u64,
        Ordering::Relaxed,
    );
}

/// Pushes state changes to subscribers. Runs inside the daemon, so watching costs no
/// IPC; clients never have to poll.
fn start_event_watcher(state: Arc<SharedState>) {
    thread::spawn(move || {
        while !state.shutdown.load(Ordering::Relaxed) {
            publish_changes(&state);
            thread::sleep(WATCH_INTERVAL);
        }
    });
}

/// Sends subscribers whatever changed since they were last told. Called by the watcher,
/// and right after each request so changes it made directly go out without waiting.
fn publish_changes(state: &Arc<SharedState>) {
    let mut hub = state.hub.lock().unwrap();
    if hub.subscribers.is_empty() {
        hub.last = None;
        return;
    }
    let watched = watch_state(state);
    let events = diff_events(hub.last.as_ref(), &watched, |id| state.core.track(id));
    broadcast(&mut hub, &state.stats, events);
    hub.last = Some(watched);
}

impl Watched {
    fn from_status(status: &PlayerStatus) -> Self {
        Self {
            current_id: status.current.as_ref().map(|t| t.id.clone()),
            queue_ids: status.queue.iter().map(|t| t.id.clone()).collect(),
            position: (
                status.position_secs,
                status.duration_secs,
                status.is_playing,
            ),
            settings: settings_of(status),
            devices: status.devices.clone(),
            message: status.playback_message.clone(),
        }
    }
}

fn settings_of(status: &PlayerStatus) -> PlayerSettings {
    PlayerSettings {
        autoplay: status.autoplay,
        repeat_mode: status.repeat_mode,
        shuffle_on: status.shuffle_on,
        volume: status.volume,
        sleep_remaining_secs: status.sleep_remaining_secs,
        lyrics_cached: status.lyrics_cached,
    }
}

/// Like [`status_snapshot`] but without cloning every queued track.
fn watch_state(state: &Arc<SharedState>) -> Watched {
    let (position_secs, mut duration_secs, is_playing) =
        (*state.position.lock().unwrap()).unwrap_or((0, 0, false));
    let current_id = state.core.cur_id();
    if duration_secs == 0 {
        duration_secs = current_id
            .as_ref()
            .and_then(|id| state.core.track(id))
            .and_then(|track| track.dur)
            .unwrap_or(0);
    }
    Watched {
        current_id,
        queue_ids: state.core.q_ids(),
        position: (position_secs, duration_secs, is_playing),
        settings: PlayerSettings {
            autoplay: state.cfg.lock().unwrap().autoplay,
            repeat_mode: *state.repeat_mode.lock().unwrap(),
            shuffle_on: *state.shuffle_on.lock().unwrap(),
            volume: *state.volume.lock().unwrap(),
            sleep_remaining_secs: state
                .sleep_deadline
                .lock()
                .unwrap()
                .map(|deadline| deadline.saturating_duration_since(Instant::now()).as_secs()),
            lyrics_cached: state.current_lyrics.lock().unwrap().is_some(),
        },
        devices: state.devices.lock().unwrap().clone(),
        message: state.playback_message.lock().unwrap().clone(),
    }
}

/// The events that turn a subscriber's view `prev` into `next`. With no `prev` (nobody
/// was subscribed) nothing is sent: new subscribers get a snapshot instead.
fn diff_events(
    prev: Option<&Watched>,
    next: &Watched,
    lookup: impl Fn(&str) -> Option<Track>,
) -> Vec<DaemonEvent> {
    let Some(prev) = prev else {
        return Vec::new();
    };
    let mut events = Vec::new();
    if prev.current_id != next.current_id {
        events.push(DaemonEvent::Track {
            current: next.current_id.as_deref().and_then(&lookup),
        });
    }
    if prev.queue_ids != next.queue_ids {
        // subscribers already hold every track that was queued or current before
        let known: HashSet<&str> = prev
            .queue_ids
            .iter()
            .map(String::as_str)
            .chain(prev.current_id.as_deref())
            .collect();
        let mut sent = HashSet::new();
        let added = next
            .queue_ids
            .iter()
            .filter(|id| !known.contains(id.as_str()) && sent.insert(id.as_str()))
            .filter_map(|id| lookup(id))
            .collect();
        events.push(DaemonEvent::Queue {
            ids: next.queue_ids.clone(),
            added,
        });
    }
    if prev.position != next.position {
        let (position_secs, duration_secs, is_playing) = next.position;
        events.push(DaemonEvent::Position {
            position_secs,
            duration_secs,
            is_playing,
        });
    }
    if prev.settings != next.settings {
        events.push(DaemonEvent::Settings {
            settings: next.settings.clone(),
        });
    }
    if prev.devices != next.devices {
        events.push(DaemonEvent::Devices {
            devices: next.devices.clone(),
        });
    }
    if prev.message != next.message {
        events.push(DaemonEvent::Message {
            text: next.message.clone(),
        });
    }
    events
}

fn apply_request(request: RpcRequest, state: &Arc<SharedState>) -> Result<String> {
    match request {
        RpcRequest::Ping => Ok("pong".to_string()),
        RpcRequest::Status => Ok("status".to_string()),
        RpcRequest::PlayTrack { track } => {
            put_track(state, &track);
            state.core.clear_queue();
            *state.playback_message.lock().unwrap() = None;
            state
                .pb_tx
                .send(PlaybackCommand::PlayNow(track.id.clone()))?;
            Ok(format!("playing {}", track.title))
        }
        RpcRequest::PlayTracks { tracks } => {
            if tracks.is_empty() {
                return Err(anyhow!("Track list is empty"));
            }
            for track in &tracks {
                put_track(state, track);
            }
            state.core.clear_queue();
            *state.playback_message.lock().unwrap() = None;
            for track in tracks.iter().skip(1) {
                state.core.enqueue(track.id.clone());
            }
            state
                .pb_tx
                .send(PlaybackCommand::PlayTrack(tracks[0].id.clone()))?;
            Ok(format!(
                "playing {} track(s) starting with {}",
                tracks.len(),
                tracks[0].title
            ))
        }
        RpcRequest::EnqueueTrack { track } => {
            put_track(state, &track);
            state.core.enqueue(track.id.clone());
            Ok(format!("queued {}", track.title))
        }
        RpcRequest::EnqueueTracks { tracks } => {
            if tracks.is_empty() {
                return Err(anyhow!("Track list is empty"));
            }
            for track in &tracks {
                put_track(state, track);
                state.core.enqueue(track.id.clone());
            }
            Ok(format!("queued {} track(s)", tracks.len()))
        }
        RpcRequest::Pause => {
            state.pb_tx.send(PlaybackCommand::Pause)?;
            Ok("paused".to_string())
        }
        RpcRequest::Resume => {
            state.pb_tx.send(PlaybackCommand::Resume)?;
            Ok("resumed".to_string())
        }
        RpcRequest::TogglePause => {
            state.pb_tx.send(PlaybackCommand::TogglePause)?;
            Ok("pause toggled".to_string())
        }
        RpcRequest::Stop => {
            state.pb_tx.send(PlaybackCommand::Stop)?;
            Ok("stopped".to_string())
        }
        RpcRequest::Next => {
            state.pb_tx.send(PlaybackCommand::Next)?;
            Ok("next".to_string())
        }
        RpcRequest::Prev => {
            state.pb_tx.send(PlaybackCommand::Prev)?;
            Ok("previous".to_string())
        }
        RpcRequest::VolumeUp => {
            state.pb_tx.send(PlaybackCommand::VolumeUp)?;
            Ok("volume up".to_string())
        }
        RpcRequest::VolumeDown => {
            state.pb_tx.send(PlaybackCommand::VolumeDown)?;
            Ok("volume down".to_string())
        }
        RpcRequest::ToggleMute => {
            state.pb_tx.send(PlaybackCommand::ToggleMute)?;
            Ok("mute toggled".to_string())
        }
        RpcRequest::ToggleRepeat => {
            state.pb_tx.send(PlaybackCommand::ToggleRepeat)?;
            Ok("repeat toggled".to_string())
        }
        RpcRequest::ToggleShuffle => {
            state.pb_tx.send(PlaybackCommand::ToggleShuffle)?;
            Ok("shuffle toggled".to_string())
        }
        RpcRequest::ToggleVisualizer => {
            state.pb_tx.send(PlaybackCommand::ToggleVisualizer)?;
            Ok("visualizer toggled".to_string())
        }
        RpcRequest::SkipForward { secs } => {
            state.pb_tx.send(PlaybackCommand::SkipForward(secs))?;
            Ok(format!("+{}s", secs))
        }
        RpcRequest::SkipBackward { secs } => {
            state.pb_tx.send(PlaybackCommand::SkipBackward(secs))?;
            Ok(format!("-{}s", secs))
        }
        RpcRequest::ListDevices => {
            state.pb_tx.send(PlaybackCommand::ListDevices)?;
            Ok("devices".to_string())
        }
        RpcRequest::SwitchDevice { name } => {
            state
                .pb_tx
                .send(PlaybackCommand::SwitchDevice(name.clone()))?;
            Ok(format!("device {name}"))
        }
        RpcRequest::ClearQueue => {
            state.core.clear_queue();
            Ok("queue cleared".to_string())
        }
        RpcRequest::SetAutoplay { enabled } => {
            let mut cfg = state.cfg.lock().unwrap();
            cfg.autoplay = enabled;
            cfg.save(&AppPaths::discover())?;
            drop(cfg);
            state.pb_tx.send(PlaybackCommand::SetAutoplay(enabled))?;
            Ok(format!(
                "autoplay {}",
                if enabled { "enabled" } else { "disabled" }
            ))
        }
        RpcRequest::SetSleep { minutes } => {
            let mut deadline = state.sleep_deadline.lock().unwrap();
            *deadline = minutes.map(|value| Instant::now() + Duration::from_secs(value * 60));
            Ok(match minutes {
                Some(value) => format!("sleep timer set for {} minute(s)", value),
                None => "sleep timer cleared".to_string(),
            })
        }
        RpcRequest::Lyrics { cached } => {
            if apply_lyrics_request(&RpcRequest::Lyrics { cached }, state)?.is_some() {
                Ok("lyrics".to_string())
            } else {
                Err(anyhow!("No lyrics found for the current track"))
            }
        }
        RpcRequest::ReloadAuth => reload_auth(&state.sc, &state.cfg, &state.auth_reload, || {
            AppConfig::load(&state.paths)
        }),
        RpcRequest::Shutdown => {
            state.shutdown.store(true, Ordering::Relaxed);
            state.pb_tx.send(PlaybackCommand::Quit)?;
            Ok("daemon shutting down".to_string())
        }
        // the snapshot itself is sent by handle_connection once this response is queued
        RpcRequest::Subscribe => Ok("subscribed".to_string()),
        RpcRequest::Stats => {
            let stats = &state.stats;
            let subscribers = state.hub.lock().unwrap().subscribers.len();
            Ok(serde_json::json!({
                "connections": stats.connections.load(Ordering::Relaxed),
                "requests": stats.requests.load(Ordering::Relaxed),
                "status_requests": stats.status_requests.load(Ordering::Relaxed),
                "events_sent": stats.events_sent.load(Ordering::Relaxed),
                "subscribers": subscribers,
            })
            .to_string())
        }
    }
}

fn put_track(state: &Arc<SharedState>, track: &Track) {
    state.core.put_tracks(vec![track.clone()]);
}

fn status_snapshot(state: &Arc<SharedState>) -> PlayerStatus {
    let (position_secs, mut duration_secs, is_playing) =
        (*state.position.lock().unwrap()).unwrap_or((0, 0, false));
    let current = state.core.cur_id().and_then(|id| state.core.track(&id));

    if duration_secs == 0 {
        duration_secs = current.as_ref().and_then(|track| track.dur).unwrap_or(0);
    }
    let queue = state.core.tracks_of(&state.core.q_ids());
    let autoplay = state.cfg.lock().unwrap().autoplay;
    let repeat_mode = *state.repeat_mode.lock().unwrap();
    let shuffle_on = *state.shuffle_on.lock().unwrap();
    let volume = *state.volume.lock().unwrap();
    let devices = state.devices.lock().unwrap().clone();
    let sleep_remaining_secs = state
        .sleep_deadline
        .lock()
        .unwrap()
        .map(|deadline| deadline.saturating_duration_since(Instant::now()).as_secs());
    let lyrics_cached = state.current_lyrics.lock().unwrap().is_some();
    let playback_message = state.playback_message.lock().unwrap().clone();

    PlayerStatus {
        current,
        queue,
        autoplay,
        repeat_mode,
        shuffle_on,
        volume,
        devices,
        position_secs,
        duration_secs,
        is_playing,
        sleep_remaining_secs,
        lyrics_cached,
        playback_message,
    }
}

fn start_playback_state_monitor(
    state: Arc<SharedState>,
    repeat_rx: Receiver<RepeatMode>,
    shuffle_rx: Receiver<bool>,
    volume_rx: Receiver<f32>,
    devices_rx: Receiver<Vec<(String, bool)>>,
    msg_rx: Receiver<String>,
) {
    thread::spawn(move || loop {
        if state.shutdown.load(Ordering::Relaxed) {
            break;
        }

        while let Ok(mode) = repeat_rx.try_recv() {
            *state.repeat_mode.lock().unwrap() = mode;
        }
        while let Ok(on) = shuffle_rx.try_recv() {
            *state.shuffle_on.lock().unwrap() = on;
        }
        while let Ok(vol) = volume_rx.try_recv() {
            *state.volume.lock().unwrap() = vol;
        }
        while let Ok(devs) = devices_rx.try_recv() {
            *state.devices.lock().unwrap() = devs;
        }
        while let Ok(message) = msg_rx.try_recv() {
            *state.playback_message.lock().unwrap() = Some(message);
        }

        thread::sleep(Duration::from_millis(50));
    });
}

/// Clears the sleep timer if it has run out, under a single lock.
fn take_expired(deadline: &Mutex<Option<Instant>>) -> bool {
    let mut deadline = deadline.lock().unwrap();
    let expired = deadline.is_some_and(|at| Instant::now() >= at);
    if expired {
        *deadline = None;
    }
    expired
}

fn start_runtime_monitor(state: Arc<SharedState>) {
    thread::spawn(move || {
        let mut last_track_id = None::<String>;

        loop {
            if state.shutdown.load(Ordering::Relaxed) {
                break;
            }

            if take_expired(&state.sleep_deadline) {
                let _ = state.pb_tx.send(PlaybackCommand::Stop);
            }

            let current = state.core.cur_id().and_then(|id| state.core.track(&id));

            if current.as_ref().map(|track| track.id.as_str()) != last_track_id.as_deref() {
                last_track_id = current.as_ref().map(|track| track.id.clone());
                if state.cfg.lock().unwrap().lyrics_enabled
                    && state.cfg.lock().unwrap().auto_fetch_lyrics
                {
                    let lyrics = current
                        .as_ref()
                        .and_then(|track| state.lyrics.lookup_track(track).ok().flatten());
                    *state.current_lyrics.lock().unwrap() = lyrics;
                } else {
                    *state.current_lyrics.lock().unwrap() = None;
                }
            }

            thread::sleep(Duration::from_millis(250));
        }
    });
}

fn reload_auth(
    client: &SoundCloudClient,
    cfg: &Mutex<AppConfig>,
    auth_reload: &Mutex<()>,
    load: impl FnOnce() -> Result<AppConfig>,
) -> Result<String> {
    // Serialize from disk read through commit without blocking config readers on file I/O.
    let _reload = auth_reload.lock().unwrap();
    let fresh = load()?;
    // Login already verifies credentials. Reload must also work offline on logout.
    let cookie = fresh.cookie_header()?;
    let mut config = cfg.lock().unwrap();
    client.apply_session_settings(
        Some(Ql::parse(&fresh.quality)),
        cookie,
        fresh.youtube_auth_user.clone(),
    );
    *config = fresh;
    Ok("YouTube session reloaded".to_string())
}

#[test]
fn overlapping_auth_reloads_read_and_commit_in_order() {
    let client = SoundCloudClient::new(Ql::Med);
    let cfg = Mutex::new(AppConfig::default());
    let gate = Mutex::new(());
    let (loaded, first_loaded) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let snapshot = |id: &str| {
        let mut config = AppConfig::default();
        config.youtube_cookie_header = Some(format!("SID={id}"));
        config.youtube_auth_user = Some(id.into());
        config
    };
    std::thread::scope(|scope| {
        let first = move || {
            let old = snapshot("1");
            loaded.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(old)
        };
        let (client, cfg, gate) = (&client, &cfg, &gate);
        scope.spawn(move || reload_auth(client, cfg, gate, first).unwrap());
        first_loaded.recv_timeout(Duration::from_secs(5)).unwrap();
        // The first snapshot is pending. A second read must be excluded here.
        assert!(gate.try_lock().is_err());
        assert!(cfg.try_lock().is_ok());
        scope.spawn(move || {
            reload_auth(client, cfg, gate, || {
                assert_eq!(cfg.lock().unwrap().youtube_auth_user.as_deref(), Some("1"));
                Ok(snapshot("2"))
            })
            .unwrap()
        });
        release.send(()).unwrap();
    });
    assert_eq!(cfg.lock().unwrap().youtube_auth_user.as_deref(), Some("2"));
    assert_eq!(client.session_settings_for_test().3.as_deref(), Some("2"));
}

#[test]
fn concurrent_reloads_commit_one_consistent_session_each() {
    let client = SoundCloudClient::new(Ql::Med);
    let cfg = Mutex::new(AppConfig::default());
    let auth_reload = Mutex::new(());
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for (quality, account) in [("low", "1"), ("high", "2")] {
            let (client, cfg, start, auth_reload) = (&client, &cfg, &start, &auth_reload);
            scope.spawn(move || {
                let mut fresh = AppConfig::default();
                fresh.quality = quality.into();
                fresh.youtube_cookie_header = Some(format!("SID={account}"));
                fresh.youtube_auth_user = Some(account.into());
                start.wait();
                reload_auth(client, cfg, auth_reload, || Ok(fresh)).unwrap();
            });
        }
    });
    let cfg = cfg.lock().unwrap();
    let (generation, quality, cookie, user) = client.session_settings_for_test();
    assert_eq!(
        generation, 2,
        "each reload must commit exactly one session update"
    );
    assert_eq!(quality, Ql::parse(&cfg.quality));
    assert_eq!(cookie, cfg.youtube_cookie_header);
    assert_eq!(user, cfg.youtube_auth_user);
}

#[cfg(all(test, unix))]
#[test]
fn reload_auth_clears_session_without_verification() {
    let mut signed_in = AppConfig::default();
    signed_in.youtube_cookie_header = Some("SID=test".into());
    signed_in.youtube_auth_user = Some("1".into());
    let client = make_client(&signed_in).unwrap();
    let cfg = Mutex::new(signed_in);
    assert!(client.authenticated());
    reload_auth(&client, &cfg, &Mutex::new(()), || Ok(AppConfig::default())).unwrap();
    assert!(!client.authenticated());
    let cfg = cfg.lock().unwrap();
    assert!(cfg.youtube_cookie_header.is_none());
    assert!(cfg.youtube_auth_user.is_none());
}

fn make_client(cfg: &AppConfig) -> Result<SoundCloudClient> {
    let client = SoundCloudClient::new(Ql::parse(&cfg.quality));
    client.set_cookie_header(cfg.cookie_header()?);
    client.set_auth_user(cfg.youtube_auth_user.clone());
    Ok(client)
}

fn apply_lyrics_request(
    request: &RpcRequest,
    state: &Arc<SharedState>,
) -> Result<Option<LyricsDoc>> {
    let RpcRequest::Lyrics { cached } = request else {
        return Ok(None);
    };
    let track = state
        .core
        .cur_id()
        .and_then(|id| state.core.track(&id))
        .ok_or_else(|| anyhow!("No track is currently playing"))?;
    if *cached {
        if let Some(doc) = state.current_lyrics.lock().unwrap().clone() {
            return Ok(Some(doc));
        }
        return state.lyrics.cached_track(&track);
    }

    if let Some(doc) = state.current_lyrics.lock().unwrap().clone() {
        return Ok(Some(doc));
    }

    let doc = state.lyrics.lookup_track(&track)?;
    *state.current_lyrics.lock().unwrap() = doc.clone();
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn settings() -> PlayerSettings {
        PlayerSettings {
            autoplay: false,
            repeat_mode: RepeatMode::Off,
            shuffle_on: false,
            volume: 1.0,
            sleep_remaining_secs: None,
            lyrics_cached: false,
        }
    }

    fn watched(current: Option<&str>, queue: &[&str]) -> Watched {
        Watched {
            current_id: current.map(String::from),
            queue_ids: queue.iter().map(|s| s.to_string()).collect(),
            position: (0, 30, true),
            settings: settings(),
            devices: vec![("Speakers".into(), true)],
            message: None,
        }
    }

    fn lookup(id: &str) -> Option<Track> {
        Some(track(id))
    }

    fn kinds(events: &[DaemonEvent]) -> Vec<&'static str> {
        events
            .iter()
            .map(|e| match e {
                DaemonEvent::Snapshot { .. } => "snapshot",
                DaemonEvent::Track { .. } => "track",
                DaemonEvent::Position { .. } => "position",
                DaemonEvent::Queue { .. } => "queue",
                DaemonEvent::Settings { .. } => "settings",
                DaemonEvent::Devices { .. } => "devices",
                DaemonEvent::Message { .. } => "message",
            })
            .collect()
    }

    #[test]
    fn nothing_changed_sends_nothing() {
        let a = watched(Some("a"), &["b", "c"]);
        assert!(diff_events(Some(&a), &a.clone(), lookup).is_empty());
    }

    #[test]
    fn no_baseline_sends_nothing() {
        // without subscribers there is no baseline; newcomers get a snapshot instead
        assert!(diff_events(None, &watched(Some("a"), &[]), lookup).is_empty());
    }

    #[test]
    fn next_sends_track_and_an_id_only_queue_diff() {
        let before = watched(Some("a"), &["b", "c"]);
        let after = watched(Some("b"), &["c"]);
        let events = diff_events(Some(&before), &after, lookup);
        assert_eq!(kinds(&events), ["track", "queue"]);
        match &events[0] {
            DaemonEvent::Track { current } => assert_eq!(current.as_ref().unwrap().id, "b"),
            _ => unreachable!(),
        }
        match &events[1] {
            DaemonEvent::Queue { ids, added } => {
                assert_eq!(ids, &["c"]);
                assert!(
                    added.is_empty(),
                    "c was already known, so no track is re-sent"
                );
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn queue_diff_carries_only_new_tracks_once() {
        let before = watched(Some("a"), &["b"]);
        let after = watched(Some("a"), &["b", "x", "a", "x"]);
        let events = diff_events(Some(&before), &after, lookup);
        match &events[..] {
            [DaemonEvent::Queue { ids, added }] => {
                assert_eq!(ids.len(), 4);
                let added: Vec<_> = added.iter().map(|t| t.id.as_str()).collect();
                assert_eq!(added, ["x"], "a is current, b was queued, x is sent once");
            }
            other => panic!("unexpected events: {:?}", kinds(other)),
        }
    }

    #[test]
    fn position_settings_devices_and_message_each_get_an_event() {
        let before = watched(Some("a"), &[]);
        let mut after = before.clone();
        after.position = (1, 30, true);
        after.settings.volume = 0.5;
        after.devices.push(("Headphones".into(), false));
        after.message = Some("Playback started".into());
        assert_eq!(
            kinds(&diff_events(Some(&before), &after, lookup)),
            ["position", "settings", "devices", "message"]
        );
    }

    #[test]
    fn shutdown_works_after_the_sleep_timer_fires() {
        let limit = Duration::from_secs(10);
        let id = format!("ytuff-sleep-{}", std::process::id());
        let dir = std::env::temp_dir().join(&id);
        let _ = std::fs::remove_dir_all(&dir);
        let endpoint = Endpoint {
            #[cfg(unix)]
            socket: dir.join("daemon.sock"),
            #[cfg(windows)]
            pipe: id,
            token_file: dir.join("daemon.token"),
            lock_file: dir.join("daemon.lock"),
        };
        let paths = AppPaths {
            config_dir: dir.clone(),
            data_dir: dir.clone(),
            cache_dir: dir.clone(),
            config_file: dir.join("config.json"),
            playlists_file: dir.join("playlists.json"),
            lyrics_dir: dir.join("lyrics"),
            downloads_dir: dir.join("downloads"),
        };
        let claim = endpoint.claim().unwrap();
        let (pb_tx, pb_rx) = mpsc::channel();
        let (exit_tx, exit_rx) = mpsc::channel();
        let state = Arc::new(SharedState {
            paths: paths.clone(),
            core: Core::new(),
            sc: Arc::new(SoundCloudClient::new(Ql::Med)),
            pb_tx,
            position: Arc::default(),
            repeat_mode: Arc::new(Mutex::new(RepeatMode::Off)),
            shuffle_on: Arc::default(),
            volume: Arc::new(Mutex::new(1.0)),
            devices: Arc::default(),
            cfg: Arc::new(Mutex::new(AppConfig::default())),
            auth_reload: Mutex::new(()),
            lyrics: LyricsClient::new(paths),
            current_lyrics: Arc::default(),
            playback_message: Arc::default(),
            sleep_deadline: Arc::default(),
            shutdown: Arc::default(),
            exit_tx,
            hub: Mutex::default(),
            stats: DaemonStats::default(),
            endpoint: endpoint.clone(),
            token: claim.token,
        });
        start_runtime_monitor(state.clone());
        start_event_watcher(state.clone());

        let (listener, server) = (claim.listener, state.clone());
        thread::spawn(move || {
            let stream = listener.accept().unwrap();
            let _ = handle_connection(stream, 1, &server);
        });
        // like the TUI: subscribed, and sending its requests on the same connection
        let (answer_tx, answers) = mpsc::channel();
        let mut conn = endpoint.connect().unwrap();
        thread::spawn(move || {
            while let Ok(Some(frame)) = ipc::read_frame::<_, ServerFrame>(&mut conn.reader) {
                if let ServerFrame::Response { id, response } = frame {
                    let _ = answer_tx.send((id, response.ok));
                }
            }
        });
        let mut request = |id, request| {
            ipc::write_frame(&mut conn.writer, &ClientFrame { id, request }).unwrap();
        };

        request(1, RpcRequest::Subscribe);
        assert_eq!(answers.recv_timeout(limit), Ok((1, true)));
        request(2, RpcRequest::SetSleep { minutes: Some(0) });
        assert_eq!(answers.recv_timeout(limit), Ok((2, true)));
        assert!(matches!(
            pb_rx.recv_timeout(limit),
            Ok(PlaybackCommand::Stop)
        ));
        thread::sleep(Duration::from_millis(100)); // let the timer thread finish that round

        request(3, RpcRequest::Shutdown);
        assert_eq!(answers.recv_timeout(limit), Ok((3, true)));
        assert!(matches!(exit_rx.recv_timeout(limit), Ok(Ok(()))));
        assert!(state.sleep_deadline.lock().unwrap().is_none());

        endpoint.release(claim.lock);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wire_format_matches_the_protocol_doc() {
        let frame = ClientFrame {
            id: 7,
            request: RpcRequest::SkipForward { secs: 10 },
        };
        assert_eq!(
            serde_json::to_value(&frame).unwrap(),
            serde_json::json!({"id": 7, "request": {"kind": "skip_forward", "secs": 10}})
        );
        let event = ServerFrame::Event {
            event: DaemonEvent::Position {
                position_secs: 3,
                duration_secs: 30,
                is_playing: true,
            },
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::json!({"type": "event", "event": {"event": "position",
                "position_secs": 3, "duration_secs": 30, "is_playing": true}})
        );
        let subscribe: ClientFrame =
            serde_json::from_str(r#"{"id":1,"request":{"kind":"subscribe"}}"#).unwrap();
        assert!(matches!(subscribe.request, RpcRequest::Subscribe));
    }
}
