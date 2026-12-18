use crate::appdata::{AppConfig, AppPaths};
use crate::core::track::Track;
use crate::core::Core;
use crate::lyrics::{LyricsClient, LyricsDoc};
use crate::playback::{self, PlaybackCommand, RepeatMode};
use crate::sources::soundcloud::{Ql, SoundCloudClient};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const RPC_IO_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RpcRequest {
    Ping,
    Status,
    PlayTrack { track: Track },
    PlayTracks { tracks: Vec<Track> },
    EnqueueTrack { track: Track },
    EnqueueTracks { tracks: Vec<Track> },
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
    SkipForward { secs: u64 },
    SkipBackward { secs: u64 },
    ListDevices,
    SwitchDevice { name: String },
    ClearQueue,
    SetAutoplay { enabled: bool },
    SetSleep { minutes: Option<u64> },
    Lyrics { cached: bool },
    ReloadAuth,
    Shutdown,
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

    let addr = state.cfg.lock().unwrap().daemon_addr.clone();
    let listener =
        TcpListener::bind(&addr).with_context(|| format!("Could not bind daemon on {}", addr))?;
    listener
        .set_nonblocking(true)
        .context("Could not switch daemon socket to non-blocking mode")?;

    while !state.shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let state = state.clone();
                thread::spawn(move || {
                    let _ = handle_client(stream, &state);
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(err) => return Err(err.into()),
        }
    }

    Ok(())
}

pub fn send_request(addr: &str, request: &RpcRequest) -> Result<RpcResponse> {
    let mut stream =
        TcpStream::connect(addr).with_context(|| format!("Could not connect to {}", addr))?;
    stream
        .set_nodelay(true)
        .context("Could not enable TCP_NODELAY")?;
    stream
        .set_read_timeout(Some(RPC_IO_TIMEOUT))
        .context("Could not set RPC read timeout")?;
    stream
        .set_write_timeout(Some(RPC_IO_TIMEOUT))
        .context("Could not set RPC write timeout")?;
    stream.write_all(serde_json::to_string(request)?.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let mut line = String::new();
    let bytes = BufReader::new(stream).read_line(&mut line)?;
    if bytes == 0 || line.trim().is_empty() {
        return Err(anyhow!(
            "Daemon closed the connection without sending a response"
        ));
    }
    let response = serde_json::from_str::<RpcResponse>(&line)?;
    if response.ok {
        Ok(response)
    } else {
        Err(anyhow!(response.message))
    }
}

pub fn ensure_daemon(paths: &AppPaths) -> Result<()> {
    let cfg = AppConfig::load(paths)?;
    if send_request(&cfg.daemon_addr, &RpcRequest::Ping).is_ok() {
        return Ok(());
    }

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

    for _ in 0..30 {
        thread::sleep(Duration::from_millis(150));
        if send_request(&cfg.daemon_addr, &RpcRequest::Ping).is_ok() {
            return Ok(());
        }
    }

    Err(anyhow!("Daemon did not become ready in time"))
}

pub fn shutdown_and_wait(addr: &str, timeout: Duration) -> Result<()> {
    match send_request(addr, &RpcRequest::Shutdown) {
        Ok(_) => {}
        Err(err) => {
            if send_request(addr, &RpcRequest::Ping).is_err() {
                return Ok(());
            }
            return Err(err);
        }
    }

    let deadline = Instant::now() + timeout;
    loop {
        if send_request(addr, &RpcRequest::Ping).is_err() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("Daemon did not stop in time"));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn handle_client(mut stream: TcpStream, state: &Arc<SharedState>) -> Result<()> {
    stream
        .set_read_timeout(Some(RPC_IO_TIMEOUT))
        .context("Could not set client read timeout")?;
    stream
        .set_write_timeout(Some(RPC_IO_TIMEOUT))
        .context("Could not set client write timeout")?;

    let mut line = String::new();
    match BufReader::new(stream.try_clone()?).read_line(&mut line) {
        Ok(0) => return Ok(()),
        Ok(_) => {}
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            return Ok(());
        }
        Err(err) => return Err(err.into()),
    }

    if line.trim().is_empty() {
        return Ok(());
    }

    let request = serde_json::from_str::<RpcRequest>(&line)?;
    let mut response = match apply_request(request.clone(), state) {
        Ok(message) => RpcResponse {
            ok: true,
            message,
            status: Some(status_snapshot(state)),
            lyrics: None,
        },
        Err(err) => RpcResponse {
            ok: false,
            message: err.to_string(),
            status: Some(status_snapshot(state)),
            lyrics: None,
        },
    };

    if let RpcRequest::Lyrics { .. } = &request {
        response.lyrics = apply_lyrics_request(&request, state).ok().flatten();
    }

    stream.write_all(serde_json::to_string(&response)?.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    Ok(())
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

fn start_runtime_monitor(state: Arc<SharedState>) {
    thread::spawn(move || {
        let mut last_track_id = None::<String>;

        loop {
            if state.shutdown.load(Ordering::Relaxed) {
                break;
            }

            if let Some(deadline) = *state.sleep_deadline.lock().unwrap() {
                if Instant::now() >= deadline {
                    let _ = state.pb_tx.send(PlaybackCommand::Stop);
                    *state.sleep_deadline.lock().unwrap() = None;
                }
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
    let snapshot = |id: &str| AppConfig {
        youtube_cookie_header: Some(format!("SID={id}")),
        youtube_auth_user: Some(id.into()),
        ..AppConfig::default()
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
                let fresh = AppConfig {
                    quality: quality.into(),
                    youtube_cookie_header: Some(format!("SID={account}")),
                    youtube_auth_user: Some(account.into()),
                    ..AppConfig::default()
                };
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
    let signed_in = AppConfig {
        youtube_cookie_header: Some("SID=test".into()),
        youtube_auth_user: Some("1".into()),
        ..AppConfig::default()
    };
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
