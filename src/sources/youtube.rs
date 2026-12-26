use crate::core::track::{Acc, Track};
use crate::proxy::{append_ytdlp_proxy_args, apply_command_proxy, apply_reqwest_proxy};
use anyhow::{anyhow, Context, Result};
use percent_encoding::percent_decode_str;
use reqwest::blocking::Client;
use reqwest::header::{
    HeaderName, HeaderValue, ACCEPT, CONTENT_RANGE, CONTENT_TYPE, RANGE, REFERER, USER_AGENT,
};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::fs;
use std::io::Write;
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;

const API_BASE: &str = "https://music.youtube.com/youtubei/v1";
const VIDEO_API_BASE: &str = "https://www.youtube.com/youtubei/v1";
const MUSIC_ORIGIN: &str = "https://music.youtube.com";
const MUSIC_REFERER: &str = "https://music.youtube.com/";
const VIDEO_ORIGIN: &str = "https://www.youtube.com";
const VIDEO_REFERER: &str = "https://www.youtube.com/";
const TV_REFERER: &str = "https://www.youtube.com/tv";
const WEB_REMIX_CLIENT_VERSION: &str = "1.20260502.01.00";
const SEARCH_SONGS_FILTER: &str = "EgWKAQIIAWoKEAkQBRAKEAMQBA%3D%3D";
const VISITOR_PREFIXES: [&str; 2] = ["Cgt", "Cgs"];
const STREAM_DOWNLOAD_CHUNK_BYTES: u64 = 1024 * 1024 * 2;
const YT_DLP_TIMEOUT_SECS: u64 = 30;
const HOME_BROWSE_ID: &str = "FEmusic_home";
const LIBRARY_PLAYLISTS_BROWSE_ID: &str = "FEmusic_liked_playlists";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Ql {
    Low,
    Med,
    High,
}

impl Ql {
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "low" => Self::Low,
            "medium" | "med" => Self::Med,
            _ => Self::High,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Med => "medium",
            Self::High => "high",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct YtState {
    pub ready: bool,
    pub user: bool,
    pub name: Option<String>,
    pub msg: Option<String>,
    pub ql: String,
}

// Preserve the resolver's cookie without requiring a valid HTTP header until download.
#[derive(Clone)]
struct DownloadCookie(String);

impl std::fmt::Debug for DownloadCookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Clone, Debug)]
pub struct YtStream {
    pub url: String,
    pub duration_secs: Option<u64>,
    pub headers: Vec<(String, String)>,
    // Keep fallback cookies out of the headers passed to FFmpeg.
    download_cookie: Option<DownloadCookie>,
    resolution: Arc<()>,
}

#[derive(Clone, Debug)]
struct AccountInfo {
    name: String,
    _email: Option<String>,
    _channel_handle: Option<String>,
}

// Lock ordering invariant: never acquire `inflight` while holding `session` or `stream_cache`.
// Nested lock order: inflight -> session -> stream_cache -> audio_cache.
pub struct YouTubeClient {
    http: Client,
    media_http: Client,
    session: Mutex<SessionState>,
    stream_cache: Mutex<HashMap<String, CachedStream>>,
    audio_cache: Mutex<AudioCacheState>,
    #[cfg(test)]
    fail_native: bool,
    inflight: Mutex<HashMap<String, Arc<InFlightResolve>>>,
}

#[derive(Clone)]
struct SessionState {
    ql: Ql,
    cookie_header: Option<String>,
    auth_user: Option<String>,
    visitor_data: Option<String>,
    generation: u64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

#[derive(Default)]
struct AudioCacheState {
    map: HashMap<String, Vec<u8>>,
    order: Vec<String>,
}

struct InFlightResolve {
    generation: u64,
    result: Mutex<Option<Result<CachedStream, String>>>,
    cv: Condvar,
    #[cfg(all(test, unix))]
    waiter_entered: std::sync::OnceLock<std::sync::mpsc::Sender<()>>,
}

#[derive(Clone, Debug)]
struct CachedStream {
    url: String,
    expires_at: u64,
    duration_secs: Option<u64>,
    headers: Vec<(String, String)>,
    download_cookie: Option<DownloadCookie>,
    resolution: Arc<()>,
}

#[derive(Clone, Copy, Debug)]
enum PlaybackClient {
    AndroidVr,
    WebSafari,
    TvDowngraded,
}

impl PlaybackClient {
    fn candidates(authenticated: bool) -> &'static [Self] {
        if authenticated {
            &[Self::TvDowngraded, Self::WebSafari]
        } else {
            &[Self::AndroidVr, Self::WebSafari]
        }
    }

    fn client_id(self) -> &'static str {
        match self {
            Self::AndroidVr => "28",
            Self::WebSafari => "1",
            Self::TvDowngraded => "7",
        }
    }

    fn client_name(self) -> &'static str {
        match self {
            Self::AndroidVr => "ANDROID_VR",
            Self::WebSafari => "WEB",
            Self::TvDowngraded => "TVHTML5",
        }
    }

    fn client_version(self) -> &'static str {
        match self {
            Self::AndroidVr => "1.70.10",
            Self::WebSafari => "2.20260114.08.00",
            Self::TvDowngraded => "5.20260114",
        }
    }

    fn user_agent(self) -> &'static str {
        match self {
            Self::AndroidVr => {
                "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip"
            }
            Self::WebSafari => {
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/15.5 Safari/605.1.15,gzip(gfe)"
            }
            Self::TvDowngraded => {
                "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version"
            }
        }
    }

    fn api_base(self) -> &'static str {
        VIDEO_API_BASE
    }

    fn origin(self) -> &'static str {
        VIDEO_ORIGIN
    }

    fn referer(self) -> &'static str {
        match self {
            Self::TvDowngraded => TV_REFERER,
            Self::AndroidVr | Self::WebSafari => VIDEO_REFERER,
        }
    }

    fn supports_cookies(self) -> bool {
        matches!(self, Self::WebSafari | Self::TvDowngraded)
    }

    fn request_body(self, visitor_data: &str, video_id: &str) -> Value {
        let client = match self {
            Self::AndroidVr => json!({
                "clientName": "ANDROID_VR",
                "clientVersion": "1.65.10",
                "osName": "Android",
                "osVersion": "12L",
                "deviceMake": "Oculus",
                "deviceModel": "Quest 3",
                "androidSdkVersion": 32,
                "gl": "US",
                "hl": "en-US",
                "userAgent": self.user_agent(),
                "visitorData": visitor_data,
            }),
            Self::WebSafari => json!({
                "clientName": "WEB",
                "clientVersion": "2.20260114.08.00",
                "gl": "US",
                "hl": "en-US",
                "userAgent": self.user_agent(),
                "visitorData": visitor_data,
            }),
            Self::TvDowngraded => json!({
                "clientName": "TVHTML5",
                "clientVersion": "5.20260114",
                "gl": "US",
                "hl": "en-US",
                "userAgent": self.user_agent(),
                "visitorData": visitor_data,
            }),
        };

        let body = json!({
            "context": {
                "client": client,
                "user": {}
            },
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true,
            "playbackContext": {
                "contentPlaybackContext": {
                    "html5Preference": "HTML5_PREF_WANTS"
                }
            }
        });

        body
    }
}

#[derive(Clone, Copy, Debug)]
enum LegacyStreamPlaybackClient {
    TvHtml5,
    TvEmbedded,
    Web,
}

impl LegacyStreamPlaybackClient {
    fn all() -> [Self; 3] {
        [Self::TvEmbedded, Self::TvHtml5, Self::Web]
    }

    fn client_id(self) -> &'static str {
        match self {
            Self::TvHtml5 => "7",
            Self::Web => "1",
            Self::TvEmbedded => "56",
        }
    }

    fn client_name(self) -> &'static str {
        match self {
            Self::TvHtml5 => "TVHTML5",
            Self::Web => "WEB",
            Self::TvEmbedded => "WEB_EMBEDDED_PLAYER",
        }
    }

    fn client_version(self) -> &'static str {
        match self {
            Self::TvHtml5 => "5.20260707",
            Self::Web => "2.20260708.00.00",
            Self::TvEmbedded => "2.20260708.00.00",
        }
    }

    fn user_agent(self) -> &'static str {
        match self {
            Self::TvHtml5 => {
                "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version"
            }
            Self::Web => {
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36"
            }
            Self::TvEmbedded => {
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36"
            }
        }
    }

    fn login_supported(self) -> bool {
        true
    }

    fn request_body(self, visitor_data: &str, data_sync_id: Option<&str>, video_id: &str) -> Value {
        let client = match self {
            Self::TvHtml5 => json!({
                "clientName": "TVHTML5",
                "clientVersion": "5.20260707",
                "gl": "US",
                "hl": "en-US",
                "visitorData": visitor_data,
            }),
            Self::Web => json!({
                "clientName": "WEB",
                "clientVersion": "2.20260708.00.00",
                "gl": "US",
                "hl": "en-US",
                "visitorData": visitor_data,
            }),
            Self::TvEmbedded => json!({
                "clientName": "WEB_EMBEDDED_PLAYER",
                "clientVersion": "2.20260708.00.00",
                "gl": "US",
                "hl": "en-US",
                "visitorData": visitor_data,
            }),
        };

        let mut user = json!({});
        if self.login_supported() {
            if let Some(data_sync_id) = data_sync_id {
                user["onBehalfOfUser"] = Value::String(data_sync_id.to_string());
            }
        }

        let mut body = json!({
            "context": {
                "client": client,
                "user": user
            },
            "videoId": video_id,
        });

        if matches!(self, Self::TvEmbedded) {
            body["context"]["thirdParty"] =
                json!({ "embedUrl": format!("https://www.youtube.com/watch?v={video_id}") });
        }

        body
    }
}

pub type SoundCloudClient = YouTubeClient;
pub type ScState = YtState;
pub type ScStream = YtStream;

#[allow(dead_code)]
impl YouTubeClient {
    pub fn new(ql: Ql) -> Self {
        let http = apply_reqwest_proxy(
            Client::builder()
                .timeout(Duration::from_secs(30))
                .user_agent(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:140.0) Gecko/20100101 Firefox/140.0",
            ),
        )
        .build()
        .unwrap_or_else(|_| Client::new());
        let media_http = apply_reqwest_proxy(
            Client::builder()
                .connect_timeout(Duration::from_secs(20))
                .user_agent(LegacyStreamPlaybackClient::Web.user_agent()),
        )
        .build()
        .unwrap_or_else(|_| Client::new());

        Self {
            http,
            media_http,
            session: Mutex::new(SessionState {
                ql,
                cookie_header: None,
                auth_user: None,
                visitor_data: None,
                generation: 0,
            }),
            stream_cache: Mutex::new(HashMap::new()),
            audio_cache: Mutex::new(AudioCacheState::default()),
            #[cfg(test)]
            fail_native: false,
            inflight: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_cookie_header(&self, cookie_header: Option<String>) {
        self.update_session(|session| {
            session.cookie_header = cookie_header.filter(|value| !value.trim().is_empty());
            session.visitor_data = None;
            true
        });
    }

    pub fn set_auth_user(&self, auth_user: Option<String>) {
        self.update_session(|session| {
            session.auth_user = auth_user.filter(|value| !value.trim().is_empty());
            session.visitor_data = None;
            true
        });
    }

    pub fn apply_session(&self, cookie_header: Option<String>, auth_user: Option<String>) {
        self.apply_session_settings(None, cookie_header, auth_user);
    }

    pub fn apply_session_settings(
        &self,
        quality: Option<Ql>,
        cookie_header: Option<String>,
        auth_user: Option<String>,
    ) {
        self.update_session(|session| {
            if let Some(quality) = quality {
                session.ql = quality;
            }
            session.cookie_header = cookie_header.filter(|value| !value.trim().is_empty());
            session.auth_user = auth_user.filter(|value| !value.trim().is_empty());
            session.visitor_data = None;
            true
        });
    }

    #[cfg(test)]
    pub(crate) fn session_settings_for_test(&self) -> (u64, Ql, Option<String>, Option<String>) {
        let session = lock(&self.session);
        (
            session.generation,
            session.ql,
            session.cookie_header.clone(),
            session.auth_user.clone(),
        )
    }

    pub fn clear_session(&self) {
        self.apply_session(None, None);
    }

    fn update_session(&self, update: impl FnOnce(&mut SessionState) -> bool) {
        // Cache hits bypass inflight, so exclude readers before changing the session.
        let mut inflight = lock(&self.inflight);
        let mut session = lock(&self.session);
        let mut streams = lock(&self.stream_cache);
        let mut audio = lock(&self.audio_cache);
        if update(&mut session) {
            session.generation = session.generation.wrapping_add(1);
            inflight.clear();
            streams.clear();
            *audio = AudioCacheState::default();
        }
    }

    fn quality(&self) -> Ql {
        lock(&self.session).ql
    }

    fn session_generation(&self) -> u64 {
        lock(&self.session).generation
    }

    pub fn state(&self) -> ScState {
        let ql = self.quality().as_str().to_string();
        match self.ensure_visitor_data() {
            Ok(_) => {
                let mut state = ScState {
                    ready: true,
                    user: false,
                    name: None,
                    msg: None,
                    ql,
                };

                if self.authenticated() {
                    match self.account_info() {
                        Ok(info) => {
                            state.user = true;
                            state.name = Some(info.name);
                        }
                        Err(err) => {
                            state.msg = Some(format!(
                                "Cookie auth is configured but account check failed: {err}"
                            ));
                        }
                    }
                }

                state
            }
            Err(err) => ScState {
                ready: false,
                user: false,
                name: None,
                msg: Some(err.to_string()),
                ql,
            },
        }
    }

    pub fn login(&self) -> Result<ScState> {
        lock(&self.session).visitor_data = None;
        let ql = self.quality().as_str().to_string();
        if self.authenticated() {
            let info = self.account_info()?;
            Ok(ScState {
                ready: true,
                user: true,
                name: Some(info.name),
                msg: None,
                ql,
            })
        } else {
            let _ = self.ensure_visitor_data()?;
            Ok(ScState {
                ready: true,
                user: false,
                name: None,
                msg: None,
                ql,
            })
        }
    }

    pub fn logout(&self) -> Result<ScState> {
        self.clear_session();
        Ok(self.state())
    }

    pub fn search(&self, q: &str, lim: usize) -> Result<Vec<Track>> {
        let q = q.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }

        if is_soundcloud_url(q) {
            return Ok(self.resolve(q)?.into_iter().collect());
        }

        let rsp = self.search_request(q, Some(SEARCH_SONGS_FILTER))?;
        Ok(parse_search_results(&rsp, lim))
    }

    pub fn search_catalog(&self, q: &str, lim: usize) -> Result<Vec<Track>> {
        let q = q.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }

        if is_soundcloud_url(q) {
            return Ok(self.resolve(q)?.into_iter().collect());
        }

        let rsp = self.search_request(q, None)?;
        Ok(parse_search_results(&rsp, lim))
    }

    pub fn search_suggestions(&self, q: &str, lim: usize) -> Result<Vec<String>> {
        let q = q.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }

        let rsp = self.web_remix_request(
            "music/get_search_suggestions",
            json!({
                "input": q,
            }),
        )?;
        Ok(parse_search_suggestions(&rsp, lim))
    }

    fn search_request(&self, q: &str, params: Option<&str>) -> Result<Value> {
        let mut body = json!({
            "query": q,
        });
        if let Some(params) = params {
            body["params"] = Value::String(params.to_string());
        }
        self.web_remix_request("search", body)
    }

    pub fn authenticated(&self) -> bool {
        lock(&self.session).cookie_header.is_some()
    }

    pub fn account_feed(&self, home_limit: usize, playlist_limit: usize) -> Result<Vec<Track>> {
        let mut items = self.home_feed(home_limit)?;
        if self.authenticated() {
            if let Ok(playlists) = self.library_playlists(playlist_limit) {
                append_unique_tracks(
                    &mut items,
                    playlists,
                    home_limit.saturating_add(playlist_limit),
                );
            }
        }
        Ok(items)
    }

    pub fn home_feed(&self, limit: usize) -> Result<Vec<Track>> {
        let rsp = self.browse(json!({ "browseId": HOME_BROWSE_ID }))?;
        Ok(parse_home_feed(&rsp, limit))
    }

    pub fn library_playlists(&self, limit: usize) -> Result<Vec<Track>> {
        self.ensure_authenticated_action("library playlists")?;
        let rsp = self.browse(json!({ "browseId": LIBRARY_PLAYLISTS_BROWSE_ID }))?;
        Ok(parse_library_playlists(&rsp, limit))
    }

    pub fn like_song(&self, video_id: &str) -> Result<()> {
        self.ensure_authenticated_action("like songs")?;
        let video_id = video_id.trim();
        if video_id.is_empty() {
            return Err(anyhow!("Track is missing a YouTube video id"));
        }

        let _ = self.web_remix_request(
            "like/like",
            json!({
                "target": {
                    "videoId": video_id,
                }
            }),
        )?;
        Ok(())
    }

    pub fn browse_page(&self, browse_id: &str, limit: usize) -> Result<(String, Vec<Track>)> {
        let browse_id = normalize_browse_id(browse_id);
        let rsp = self.browse(json!({ "browseId": browse_id }))?;
        if is_artist_page(&rsp) {
            return Ok(parse_artist_page(&rsp, limit));
        }

        let title = browse_page_title(&rsp).unwrap_or_else(|| browse_id.clone());
        let tracks = parse_collection_tracks(&rsp, limit);
        if !tracks.is_empty() {
            return Ok((title, tracks));
        }
        Ok((title, parse_home_feed(&rsp, limit)))
    }

    pub fn watch_next(&self, seed: &Track, limit: usize) -> Result<Vec<Track>> {
        if !seed.is_playable_remote() {
            return Ok(Vec::new());
        }

        let Some(video_id) = seed.remote_video_id() else {
            return Ok(Vec::new());
        };

        let rsp = self.next(json!({
            "enablePersistentPlaylistPanel": true,
            "isAudioOnly": true,
            "tunerSettingValue": "AUTOMIX_SETTING_NORMAL",
            "videoId": video_id,
            "playlistId": format!("RDAMVM{video_id}"),
            "watchEndpointMusicSupportedConfigs": {
                "watchEndpointMusicConfig": {
                    "hasPersistentPlaylistPanel": true,
                    "musicVideoType": "MUSIC_VIDEO_TYPE_ATV"
                }
            }
        }))?;

        Ok(parse_watch_next_tracks(&rsp, &seed.id, limit))
    }

    pub fn resolve(&self, url: &str) -> Result<Option<Track>> {
        let video_id = match extract_video_id(url) {
            Some(id) => id,
            None => return Ok(None),
        };

        let player = self.fetch_player_metadata(&video_id)?;
        Ok(Some(track_from_player(&video_id, &player)))
    }

    pub fn stream(&self, tr: &Track) -> Result<ScStream> {
        if !tr.is_sc() {
            return Err(anyhow!("Track is not from YouTube"));
        }

        if tr.acc == Some(Acc::Block) {
            return Err(anyhow!("This YouTube track is blocked"));
        }

        let cached = match self.cached_stream(&tr.id) {
            Some(cached) => cached,
            None => {
                let generation = self.session_generation();
                match self.resolve_stream_deduped(&tr.id) {
                    // Login or logout discards the old account's stream. Retry
                    // once so the track still plays under the new session.
                    Err(_) if self.session_generation() != generation => {
                        self.resolve_stream_deduped(&tr.id)?
                    }
                    result => result?,
                }
            }
        };
        let duration_secs = cached.duration_secs.or(tr.dur);
        Ok(ScStream {
            url: cached.url,
            duration_secs,
            headers: cached.headers,
            download_cookie: cached.download_cookie,
            resolution: cached.resolution,
        })
    }

    fn video_id(id: &str) -> &str {
        id.strip_prefix("yt:")
            .or_else(|| id.strip_prefix("sc:"))
            .unwrap_or(id)
    }

    fn cached_stream(&self, track_id: &str) -> Option<CachedStream> {
        let cache = lock(&self.stream_cache);
        cache
            .get(Self::video_id(track_id))
            .and_then(|cached| (cached.expires_at > now() + 30).then(|| cached.clone()))
    }

    fn publish_resolution(
        &self,
        track_id: &str,
        slot: &Arc<InFlightResolve>,
        mut resolved: Result<CachedStream>,
    ) -> Result<CachedStream> {
        let mut inflight = lock(&self.inflight);
        let session = lock(&self.session);
        if session.generation != slot.generation {
            resolved = Err(anyhow!("YouTube session changed during stream resolution"));
        }
        // Retire before waking waiters, including on failure. A newer refresh
        // may already own the entry after invalidation.
        if inflight
            .get(track_id)
            .is_some_and(|current| Arc::ptr_eq(current, slot))
        {
            if let Ok(cached) = &resolved {
                lock(&self.stream_cache).insert(track_id.to_string(), cached.clone());
            }
            inflight.remove(track_id);
        }
        *lock(&slot.result) = Some(match &resolved {
            Ok(stream) => Ok(stream.clone()),
            Err(err) => Err(format!("{err:#}")),
        });
        slot.cv.notify_all();
        resolved
    }

    fn resolve_stream_deduped(&self, id: &str) -> Result<CachedStream> {
        let track_id = Self::video_id(id);
        struct InflightGuard<'a> {
            client: &'a YouTubeClient,
            track_id: &'a str,
            slot: Arc<InFlightResolve>,
            done: bool,
        }

        impl Drop for InflightGuard<'_> {
            fn drop(&mut self) {
                if !self.done {
                    let _ = self.client.publish_resolution(
                        self.track_id,
                        &self.slot,
                        Err(anyhow!("stream resolve aborted")),
                    );
                }
            }
        }

        let slot = {
            let mut inflight = lock(&self.inflight);
            if let Some(cached) = self.cached_stream(id) {
                return Ok(cached);
            }
            if let Some(existing) = inflight.get(track_id) {
                Arc::clone(existing)
            } else {
                let session = lock(&self.session).clone();
                let slot = Arc::new(InFlightResolve {
                    generation: session.generation,
                    result: Mutex::new(None),
                    cv: Condvar::new(),
                    #[cfg(all(test, unix))]
                    waiter_entered: Default::default(),
                });
                inflight.insert(track_id.to_string(), Arc::clone(&slot));
                drop(inflight);

                let mut guard = InflightGuard {
                    client: self,
                    track_id,
                    slot: Arc::clone(&slot),
                    done: false,
                };

                let resolved = self.resolve_stream_uncached(track_id, &session);
                let resolved = self.publish_resolution(track_id, &slot, resolved);
                guard.done = true;
                return resolved;
            }
        };

        // Each upstream attempt has its own timeout. Share the leader's outcome
        // across retries. InflightGuard also wakes waiters if the leader unwinds.
        let result = lock(&slot.result);
        // Signal once per caller under the result mutex. Publication cannot
        // acquire it until wait_while atomically releases it to sleep.
        #[cfg(all(test, unix))]
        if let Some(entered) = slot.waiter_entered.get() {
            let _ = entered.send(());
        }
        let result = slot
            .cv
            .wait_while(result, |result| result.is_none())
            .unwrap_or_else(|err| err.into_inner());
        let resolved = result
            .as_ref()
            .expect("in-flight resolve finished without a result")
            .clone();
        drop(result);
        // A waiter can resume after logout even if the leader published before it.
        if self.session_generation() != slot.generation {
            return Err(anyhow!("YouTube session changed during stream resolution"));
        }
        resolved.map_err(anyhow::Error::msg)
    }

    fn check_stream_session(&self, session: &SessionState) -> Result<()> {
        anyhow::ensure!(
            self.session_generation() == session.generation,
            "YouTube session changed during stream resolution"
        );
        Ok(())
    }

    fn resolve_stream_uncached(
        &self,
        video_id: &str,
        session: &SessionState,
    ) -> Result<CachedStream> {
        if std::env::var_os("YTUFF_FORCE_YTDLP").is_some() {
            return self.resolve_stream_with_ytdlp(video_id, session);
        }

        match self.resolve_stream_with_legacy_pipeline(video_id, session) {
            Ok(stream) => Ok(stream),
            Err(legacy_err) if std::env::var_os("YTUFF_NATIVE_ONLY").is_some() => {
                Err(anyhow!("Native-only YouTube resolution failed: {legacy_err:#}"))
            }
            Err(legacy_err) => match self.resolve_stream_with_ytdlp(video_id, session) {
                Ok(stream) => Ok(stream),
                Err(ytdlp_err) => Err(anyhow!(
                    "YouTube stream resolution failed. Native clients: {legacy_err:#}. yt-dlp fallback: {ytdlp_err:#}"
                )),
            },
        }
    }

    pub fn retry_failed_download(&self, track: &Track, failed: &ScStream) -> Result<ScStream> {
        self.invalidate_stream_version(&track.id, Some(failed));
        self.stream(track)
    }

    #[cfg(test)]
    fn invalidate_stream(&self, track_id: &str) {
        self.invalidate_stream_version(track_id, None);
    }

    fn invalidate_stream_version(&self, track_id: &str, failed: Option<&ScStream>) {
        let track_id = Self::video_id(track_id);
        let mut inflight = lock(&self.inflight);
        let mut cache = lock(&self.stream_cache);
        if let Some(failed) = failed {
            // Even identical URLs can belong to different resolutions. An old
            // download must never evict a replacement or cancel its refresh.
            if !cache
                .get(track_id)
                .is_some_and(|cached| Arc::ptr_eq(&cached.resolution, &failed.resolution))
            {
                return;
            }
        } else {
            inflight.remove(track_id);
        }
        cache.remove(track_id);
        let mut audio = lock(&self.audio_cache);
        audio.map.remove(track_id);
        audio.order.retain(|id| id != track_id);
    }

    pub fn take_cached_audio(&self, track_id: &str) -> Option<Vec<u8>> {
        let track_id = Self::video_id(track_id);
        let mut audio = lock(&self.audio_cache);
        audio.order.retain(|id| id != track_id);
        audio.map.remove(track_id)
    }

    #[cfg(test)]
    fn insert_stream_cache_for_test(&self, track_id: &str, cached: CachedStream) {
        let track_id = Self::video_id(track_id);
        lock(&self.stream_cache).insert(track_id.to_string(), cached);
    }

    pub fn download_stream(&self, stream: &ScStream) -> Result<Vec<u8>> {
        let range_err = match self.download_stream_by_range(stream) {
            Ok(bytes) => return Ok(bytes),
            Err(err) => err,
        };

        self.media_request(stream)?
            .send()
            .and_then(|rsp| rsp.error_for_status())
            .context(format!(
                "Falling back to a full-body download after ranged fetch failed: {range_err:#}"
            ))?
            .bytes()
            .map(|bytes| bytes.to_vec())
            .context("Could not download YouTube audio stream")
    }

    pub fn art(&self, url: &str) -> Result<Vec<u8>> {
        Ok(self
            .with_auth(self.http.get(url), false)
            .header(ACCEPT, "*/*")
            .send()?
            .error_for_status()?
            .bytes()?
            .to_vec())
    }

    fn resolve_stream_with_legacy_pipeline(
        &self,
        video_id: &str,
        session: &SessionState,
    ) -> Result<CachedStream> {
        #[cfg(test)]
        if self.fail_native {
            anyhow::bail!("Simulated native resolution failure");
        }
        let visitor = self.visitor_for_session(session)?;
        let data_sync_id = session.stream_data_sync_id();
        let mut last_error: Option<anyhow::Error> = None;
        let mut attempts = Vec::new();

        for client in LegacyStreamPlaybackClient::all() {
            self.check_stream_session(session)?;
            let body = client.request_body(&visitor, data_sync_id.as_deref(), video_id);
            let rsp = session
                .with_stream_player_auth(
                    self.http
                        .post(format!("{VIDEO_API_BASE}/player?prettyPrint=false")),
                    client.login_supported(),
                )
                .header(ACCEPT, "application/json")
                .header(CONTENT_TYPE, "application/json")
                .header("X-Goog-Api-Format-Version", "1")
                .header("X-YouTube-Client-Name", client.client_id())
                .header("X-YouTube-Client-Version", client.client_version())
                .header("X-Origin", VIDEO_ORIGIN)
                .header("X-Goog-Visitor-Id", &visitor)
                .header(REFERER, VIDEO_REFERER)
                .header(USER_AGENT, client.user_agent())
                .json(&body)
                .send();

            match rsp {
                Ok(resp) => {
                    let json = match resp.error_for_status() {
                        Ok(resp) => match resp.json::<Value>() {
                            Ok(json) => json,
                            Err(err) => {
                                attempts.push(format!(
                                    "{}: could not parse player response: {err}",
                                    client.client_name()
                                ));
                                last_error = Some(err.into());
                                continue;
                            }
                        },
                        Err(err) => {
                            attempts.push(format!(
                                "{}: player request failed: {err}",
                                client.client_name()
                            ));
                            last_error = Some(err.into());
                            continue;
                        }
                    };
                    if playability_status(&json) != Some("OK") {
                        let reason = playability_reason(&json).unwrap_or_else(|| {
                            format!(
                                "{} returned {}",
                                client.client_name(),
                                playability_status(&json).unwrap_or("UNKNOWN")
                            )
                        });
                        let explanation =
                            explain_playability_reason(reason, session.cookie_header.is_some());
                        attempts.push(format!("{}: {explanation}", client.client_name()));
                        last_error = Some(anyhow!(explanation));
                        continue;
                    }

                    if let Some(choice) = pick_audio_stream(&json, session.ql) {
                        let stream =
                            session.native_stream(client, choice, video_duration_secs(&json));
                        self.check_stream_session(session)?;
                        if let Err(err) = self.validate_stream_url(&stream) {
                            let message = format!(
                                "{} returned a stream URL that was rejected: {err}",
                                client.client_name()
                            );
                            attempts.push(message.clone());
                            last_error = Some(anyhow!(message));
                            continue;
                        }
                        return Ok(stream);
                    }

                    let message = format!(
                        "{} returned no directly playable AAC/MP4 audio formats",
                        client.client_name()
                    );
                    attempts.push(message.clone());
                    last_error = Some(anyhow!(message));
                }
                Err(err) => {
                    attempts.push(format!("{}: {err}", client.client_name()));
                    last_error = Some(err.into());
                }
            }
        }

        let attempts = attempts.join(" | ");
        Err(last_error
            .unwrap_or_else(|| anyhow!("No playable YouTube stream was returned"))
            .context(format!("stream resolver attempts: {attempts}")))
    }

    fn resolve_stream_with_ytdlp(
        &self,
        video_id: &str,
        session: &SessionState,
    ) -> Result<CachedStream> {
        let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
        self.check_stream_session(session)?;
        let cookie_file = session.write_ytdlp_cookie_file()?;
        let format = session.ytdlp_format_selector();
        let output = self
            .run_ytdlp(
                session,
                &watch_url,
                format,
                cookie_file.as_ref().map(|file| file.path()),
            )
            .context("The yt-dlp stream resolver could not obtain a playable audio URL")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let url = stdout
            .lines()
            .find(|line| line.trim_start().starts_with("http"))
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .context("yt-dlp returned no audio URL")?;
        let mut download_cookie = session.cookie_header.clone().map(DownloadCookie);
        let headers = stdout
            .lines()
            .find_map(|line| parse_ytdlp_headers(line, &mut download_cookie))
            .unwrap_or_else(|| {
                SessionState::stream_headers(LegacyStreamPlaybackClient::Web.user_agent())
            });
        Ok(CachedStream {
            resolution: Arc::new(()),
            download_cookie,
            url: url.to_string(),
            expires_at: stream_expiration(url),
            duration_secs: stream_duration_secs(url),
            headers,
        })
    }

    fn run_ytdlp(
        &self,
        session: &SessionState,
        watch_url: &str,
        format: &str,
        cookie_file: Option<&std::path::Path>,
    ) -> Result<std::process::Output> {
        let mut common_args = vec![
            "--js-runtimes".to_string(),
            "node".to_string(),
            "--remote-components".to_string(),
            "ejs:github".to_string(),
            "--no-playlist".to_string(),
            "--check-formats".to_string(),
            "--print".to_string(),
            "%(url)s".to_string(),
            "--print".to_string(),
            "%(http_headers)j".to_string(),
            "-f".to_string(),
            format.to_string(),
        ];

        if let Some(cookie_file) = cookie_file {
            common_args.push("--cookies".to_string());
            common_args.push(cookie_file.display().to_string());
        }

        append_ytdlp_proxy_args(&mut common_args);
        common_args.push(watch_url.to_string());

        let mut failures = Vec::new();
        let mut commands = vec![("yt-dlp", common_args.clone())];

        let mut python_args = vec!["-m".to_string(), "yt_dlp".to_string()];
        python_args.extend(common_args.clone());
        commands.push(("python", python_args));

        let mut py_args = vec!["-3".to_string(), "-m".to_string(), "yt_dlp".to_string()];
        py_args.extend(common_args);
        commands.push(("py", py_args));

        for (program, args) in commands {
            self.check_stream_session(session)?;
            match run_ytdlp_command(program, &args) {
                Ok(output) if output.status.success() => return Ok(output),
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    failures.push(format!("{program}: {}", stderr.trim()));
                }
                Err(err) => failures.push(format!("{program}: {err:#}")),
            }
        }

        Err(anyhow!(
            "yt-dlp failed using every available launcher: {}",
            failures.join(" | ")
        ))
    }

    fn ensure_visitor_data(&self) -> Result<String> {
        let session = lock(&self.session).clone();
        self.visitor_for_session(&session)
    }

    fn visitor_for_session(&self, session: &SessionState) -> Result<String> {
        self.check_stream_session(session)?;
        if let Some(visitor) = &session.visitor_data {
            return Ok(visitor.clone());
        }
        let session_gen = session.generation;
        let txt = session
            .with_auth_origin(
                self.http.get("https://music.youtube.com/sw.js_data"),
                false,
                MUSIC_ORIGIN,
            )
            .send()?
            .error_for_status()?
            .text()?;

        let data: Value = serde_json::from_str(txt.strip_prefix(")]}'").unwrap_or(txt.as_str()))
            .context("Could not parse YouTube visitor data payload")?;

        let visitor = data
            .get(0)
            .and_then(|v| v.get(2))
            .and_then(Value::as_array)
            .and_then(|items| {
                items.iter().find_map(|item| {
                    item.as_str().and_then(|candidate| {
                        VISITOR_PREFIXES
                            .iter()
                            .any(|prefix| candidate.starts_with(prefix))
                            .then(|| candidate.to_string())
                    })
                })
            })
            .context("Could not extract YouTube visitor data")?;

        let mut session = lock(&self.session);
        if session.generation != session_gen {
            anyhow::bail!("YouTube session changed while fetching visitor data");
        }
        if let Some(existing) = session.visitor_data.as_ref() {
            return Ok(existing.clone());
        }
        session.visitor_data = Some(visitor.clone());
        Ok(visitor)
    }

    fn fetch_player_metadata(&self, video_id: &str) -> Result<Value> {
        let visitor = self.ensure_visitor_data()?;
        let mut last_error: Option<anyhow::Error> = None;

        for client in PlaybackClient::candidates(self.authenticated()) {
            let body = client.request_body(&visitor, video_id);
            let rsp = self
                .with_auth_origin(
                    self.http
                        .post(format!("{}/player?prettyPrint=false", client.api_base())),
                    client.supports_cookies(),
                    client.origin(),
                )
                .header(ACCEPT, "application/json")
                .header(CONTENT_TYPE, "application/json")
                .header("X-Goog-Api-Format-Version", "1")
                .header("X-YouTube-Client-Name", client.client_id())
                .header("X-YouTube-Client-Version", client.client_version())
                .header("X-Origin", client.origin())
                .header("X-Goog-Visitor-Id", &visitor)
                .header(REFERER, client.referer())
                .header(USER_AGENT, client.user_agent())
                .json(&body)
                .send();

            match rsp {
                Ok(resp) => {
                    let json = match resp.error_for_status() {
                        Ok(resp) => match resp.json::<Value>() {
                            Ok(json) => json,
                            Err(err) => {
                                last_error = Some(err.into());
                                continue;
                            }
                        },
                        Err(err) => {
                            last_error = Some(err.into());
                            continue;
                        }
                    };
                    if playability_status(&json).is_some()
                        && playability_status(&json) != Some("OK")
                    {
                        let reason = playability_reason(&json).unwrap_or_else(|| {
                            format!(
                                "{} returned {}",
                                client.client_name(),
                                playability_status(&json).unwrap_or("UNKNOWN")
                            )
                        });
                        last_error = Some(anyhow!(explain_playability_reason(
                            reason,
                            self.authenticated()
                        )));
                        continue;
                    }
                    if json.get("videoDetails").is_some() {
                        return Ok(json);
                    }
                    last_error = Some(anyhow!(
                        "{} returned no videoDetails payload",
                        client.client_name()
                    ));
                }
                Err(err) => last_error = Some(err.into()),
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow!("Could not resolve YouTube track metadata")))
    }

    fn media_request(&self, stream: &ScStream) -> Result<reqwest::blocking::RequestBuilder> {
        self.media_request_from_headers(
            &stream.url,
            &stream.headers,
            stream.download_cookie.as_ref(),
        )
    }

    fn media_request_from_headers(
        &self,
        url: &str,
        headers: &[(String, String)],
        cookie: Option<&DownloadCookie>,
    ) -> Result<reqwest::blocking::RequestBuilder> {
        let mut builder = self.media_http.get(url).header(ACCEPT, "*/*");
        for (name, value) in headers {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                builder = builder.header(name, value);
            }
        }
        if let Some(cookie) = cookie {
            let mut value =
                HeaderValue::from_str(&cookie.0).context("Invalid YouTube download cookie")?;
            value.set_sensitive(true);
            // reqwest 0.11's single-header setter resets the sensitive flag.
            let mut private = reqwest::header::HeaderMap::new();
            private.insert(reqwest::header::COOKIE, value);
            builder = builder.headers(private);
        }
        Ok(builder)
    }

    fn validate_stream_url(&self, stream: &CachedStream) -> Result<()> {
        let response = self
            .media_request_from_headers(
                &stream.url,
                &stream.headers,
                stream.download_cookie.as_ref(),
            )?
            .header(RANGE, "bytes=0-0")
            .send()?
            .error_for_status()?;
        if matches!(
            response.status(),
            StatusCode::OK | StatusCode::PARTIAL_CONTENT
        ) {
            Ok(())
        } else {
            Err(anyhow!("unexpected HTTP status {}", response.status()))
        }
    }

    fn download_stream_by_range(&self, stream: &ScStream) -> Result<Vec<u8>> {
        let first_end = STREAM_DOWNLOAD_CHUNK_BYTES.saturating_sub(1);
        let first = self
            .media_request(stream)?
            .header(RANGE, format!("bytes=0-{first_end}"))
            .send()?
            .error_for_status()?;

        match first.status() {
            StatusCode::OK => {
                return Ok(first.bytes()?.to_vec());
            }
            StatusCode::PARTIAL_CONTENT => {}
            status => {
                return Err(anyhow!(
                    "Unexpected status {status} when requesting an initial stream chunk"
                ));
            }
        }

        let total = first
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_total_len_from_content_range)
            .context("Missing total stream length in Content-Range header")?;

        let first_bytes = first.bytes()?.to_vec();
        if first_bytes.len() as u64 >= total {
            return Ok(first_bytes);
        }

        let mut out = Vec::with_capacity(total.min(usize::MAX as u64) as usize);
        out.extend_from_slice(&first_bytes);

        while (out.len() as u64) < total {
            let start = out.len() as u64;
            let end = (start + STREAM_DOWNLOAD_CHUNK_BYTES - 1).min(total - 1);
            let chunk = self
                .media_request(stream)?
                .header(RANGE, format!("bytes={start}-{end}"))
                .send()
                .with_context(|| format!("Could not request stream bytes {start}-{end}"))?
                .error_for_status()
                .with_context(|| format!("YouTube rejected stream bytes {start}-{end}"))?;

            if chunk.status() != StatusCode::PARTIAL_CONTENT {
                return Err(anyhow!(
                    "Expected partial content for stream bytes {start}-{end}, got {}",
                    chunk.status()
                ));
            }

            let bytes = chunk.bytes()?.to_vec();
            if bytes.is_empty() {
                return Err(anyhow!(
                    "YouTube returned an empty body for stream bytes {start}-{end}"
                ));
            }

            out.extend_from_slice(&bytes);
        }

        Ok(out)
    }

    fn account_info(&self) -> Result<AccountInfo> {
        let visitor = self.ensure_visitor_data()?;
        let body = json!({
            "context": {
                "client": {
                    "clientName": "WEB_REMIX",
                    "clientVersion": WEB_REMIX_CLIENT_VERSION,
                    "gl": "US",
                    "hl": "en-US",
                    "visitorData": visitor,
                },
                "user": {}
            }
        });

        let rsp = self
            .with_auth(
                self.http
                    .post(format!("{API_BASE}/account/account_menu?prettyPrint=false")),
                true,
            )
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/json")
            .header("X-Goog-Api-Format-Version", "1")
            .header("X-YouTube-Client-Name", "67")
            .header("X-YouTube-Client-Version", WEB_REMIX_CLIENT_VERSION)
            .header("X-Origin", MUSIC_ORIGIN)
            .header("X-Goog-Visitor-Id", visitor)
            .header(REFERER, MUSIC_REFERER)
            .header(
                USER_AGENT,
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:140.0) Gecko/20100101 Firefox/140.0",
            )
            .json(&body)
            .send()?
            .error_for_status()?
            .json::<Value>()?;

        let header = rsp
            .pointer("/actions/0/openPopupAction/popup/multiPageMenuRenderer/header/activeAccountHeaderRenderer")
            .context("Authenticated account data was not returned")?;

        Ok(AccountInfo {
            name: run_text(header.pointer("/accountName/runs"))
                .context("Authenticated account name was not returned")?,
            _email: run_text(header.pointer("/email/runs")),
            _channel_handle: run_text(header.pointer("/channelHandle/runs")),
        })
    }

    fn browse(&self, body: Value) -> Result<Value> {
        self.web_remix_request("browse", body)
    }

    fn next(&self, body: Value) -> Result<Value> {
        self.web_remix_request("next", body)
    }

    fn web_remix_request(&self, endpoint: &str, body: Value) -> Result<Value> {
        let session = lock(&self.session).clone();
        let visitor = self.visitor_for_session(&session)?;
        let request = self.build_web_remix_request(endpoint, body, &session, &visitor);
        Ok(request.send()?.error_for_status()?.json::<Value>()?)
    }

    fn build_web_remix_request(
        &self,
        endpoint: &str,
        mut body: Value,
        session: &SessionState,
        visitor: &str,
    ) -> reqwest::blocking::RequestBuilder {
        body["context"] = json!({
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": WEB_REMIX_CLIENT_VERSION,
                "gl": "US",
                "hl": "en-US",
                "visitorData": visitor,
            },
            "user": {}
        });

        session
            .with_auth_origin(
                self.http
                    .post(format!("{API_BASE}/{endpoint}?prettyPrint=false")),
                true,
                MUSIC_ORIGIN,
            )
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/json")
            .header("X-Goog-Api-Format-Version", "1")
            .header("X-YouTube-Client-Name", "67")
            .header("X-YouTube-Client-Version", WEB_REMIX_CLIENT_VERSION)
            .header("X-Origin", MUSIC_ORIGIN)
            .header("X-Goog-Visitor-Id", visitor)
            .header(REFERER, MUSIC_REFERER)
            .header(
                USER_AGENT,
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:140.0) Gecko/20100101 Firefox/140.0",
            )
            .json(&body)
    }

    fn ensure_authenticated_action(&self, action: &str) -> Result<()> {
        if self.authenticated() {
            Ok(())
        } else {
            Err(anyhow!("Sign in with YouTube cookies to load {action}"))
        }
    }

    fn with_auth(
        &self,
        builder: reqwest::blocking::RequestBuilder,
        login: bool,
    ) -> reqwest::blocking::RequestBuilder {
        self.with_auth_origin(builder, login, MUSIC_ORIGIN)
    }

    fn with_auth_origin(
        &self,
        builder: reqwest::blocking::RequestBuilder,
        login: bool,
        origin: &str,
    ) -> reqwest::blocking::RequestBuilder {
        let session = lock(&self.session).clone();
        session.with_auth_origin(builder, login, origin)
    }
}

impl SessionState {
    fn stream_headers(user_agent: &str) -> Vec<(String, String)> {
        vec![
            ("User-Agent".to_string(), user_agent.to_string()),
            ("Referer".to_string(), VIDEO_REFERER.to_string()),
        ]
    }

    fn native_stream(
        &self,
        client: LegacyStreamPlaybackClient,
        choice: AudioChoice,
        duration: Option<u64>,
    ) -> CachedStream {
        CachedStream {
            resolution: Arc::new(()),
            duration_secs: duration.or_else(|| stream_duration_secs(&choice.url)),
            url: choice.url,
            expires_at: choice.expires_at,
            headers: Self::stream_headers(client.user_agent()),
            download_cookie: self.cookie_header.clone().map(DownloadCookie),
        }
    }

    fn with_stream_player_auth(
        &self,
        builder: reqwest::blocking::RequestBuilder,
        login_supported: bool,
    ) -> reqwest::blocking::RequestBuilder {
        let mut builder = builder;

        if login_supported {
            if let Some(cookie) = self.cookie_header.as_ref() {
                builder = builder.header("Cookie", cookie);
            }
            let auth_user = self.auth_user.as_deref().unwrap_or("0");
            builder = builder.header("X-Goog-AuthUser", auth_user);
            if let Some(auth_header) =
                sapisid_hash_from_cookie(self.cookie_header.as_deref(), VIDEO_ORIGIN)
            {
                builder = builder.header("Authorization", auth_header);
            }
        }

        builder
    }

    fn stream_data_sync_id(&self) -> Option<String> {
        let cookie_map = parse_cookie_header(self.cookie_header.as_deref()?);
        let raw = cookie_map.get("DATASYNC_ID")?.trim();
        if raw.is_empty() {
            return None;
        }

        Some(if !raw.contains("||") {
            raw.to_string()
        } else if raw.ends_with("||") {
            raw.trim_end_matches('|').to_string()
        } else {
            raw.split("||").last().unwrap_or(raw).to_string()
        })
    }

    fn write_ytdlp_cookie_file(&self) -> Result<Option<tempfile::NamedTempFile>> {
        let Some(cookie_header) = self.cookie_header.as_deref() else {
            return Ok(None);
        };

        let mut cookie_map = parse_cookie_header(cookie_header);
        // Netscape records are tab-separated, one per line. Drop the whole
        // malformed pair so its contents cannot create another record.
        cookie_map.retain(|name, value| {
            !name.contains(char::is_control) && !value.contains(char::is_control)
        });
        if cookie_map.is_empty() {
            return Ok(None);
        }

        let mut file = tempfile::NamedTempFile::new().context("Creating yt-dlp cookie file")?;
        let mut out = String::from("# Netscape HTTP Cookie File\n");

        for (name, value) in cookie_map {
            out.push_str(&format!(
                ".youtube.com\tTRUE\t/\tTRUE\t2147483647\t{name}\t{value}\n"
            ));
        }

        file.write_all(out.as_bytes())
            .context("Writing yt-dlp cookies")?;
        Ok(Some(file))
    }

    fn ytdlp_format_selector(&self) -> &'static str {
        match self.ql {
            Ql::Low => {
                "bestaudio[ext=m4a][abr<=96]/bestaudio[abr<=96]/bestaudio[ext=m4a]/bestaudio"
            }
            Ql::Med => {
                "bestaudio[ext=m4a][abr<=128]/bestaudio[abr<=128]/bestaudio[ext=m4a]/bestaudio"
            }
            Ql::High => "bestaudio[ext=m4a]/bestaudio",
        }
    }

    fn with_auth_origin(
        &self,
        builder: reqwest::blocking::RequestBuilder,
        login: bool,
        origin: &str,
    ) -> reqwest::blocking::RequestBuilder {
        let mut builder = builder;

        if let Some(cookie) = self.cookie_header.as_ref() {
            builder = builder.header("Cookie", cookie);
            let auth_user = self.auth_user.as_deref().unwrap_or("0");
            builder = builder.header("X-Goog-AuthUser", auth_user);
        }

        if login {
            if let Some(auth_header) =
                sapisid_hash_from_cookie(self.cookie_header.as_deref(), origin)
            {
                builder = builder.header("Authorization", auth_header);
            }
        }

        builder
    }
}

fn sapisid_hash_from_cookie(cookie_header: Option<&str>, origin: &str) -> Option<String> {
    let cookie_map = parse_cookie_header(cookie_header?);
    let sapisid = cookie_map
        .get("SAPISID")
        .or_else(|| cookie_map.get("__Secure-3PAPISID"))?;
    let now = now();
    let hash = sha1_hex(&format!("{now} {sapisid} {origin}"));
    Some(format!("SAPISIDHASH {now}_{hash}"))
}

fn parse_ytdlp_headers(
    line: &str,
    download_cookie: &mut Option<DownloadCookie>,
) -> Option<Vec<(String, String)>> {
    let object = serde_json::from_str::<serde_json::Map<String, Value>>(line.trim()).ok()?;
    let mut headers = Vec::new();
    for (name, value) in object {
        // Only a missing Cookie permits fallback to the stored account cookie.
        // Inspect the key before filtering out non-string JSON values.
        if name.trim().eq_ignore_ascii_case("cookie") {
            *download_cookie = value
                .as_str()
                .filter(|raw| HeaderValue::from_str(raw).is_ok())
                .map(|raw| DownloadCookie(raw.to_owned()));
        } else if let Value::String(value) = value {
            headers.push((name, value));
        }
    }
    (!headers.is_empty()).then_some(headers)
}

fn run_ytdlp_command(program: &str, args: &[String]) -> Result<std::process::Output> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    apply_command_proxy(&mut cmd);
    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(YT_DLP_TIMEOUT_SECS);

    loop {
        if let Some(status) = child.try_wait()? {
            return child.wait_with_output().map_err(|err| {
                anyhow!(format!(
                    "Could not read yt-dlp output after {status}: {err}"
                ))
            });
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(anyhow!(format!(
                "yt-dlp timed out after {} seconds",
                YT_DLP_TIMEOUT_SECS
            )));
        }

        std::thread::sleep(Duration::from_millis(100));
    }
}

fn parse_search_results(rsp: &Value, lim: usize) -> Vec<Track> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let Some(sections) = rsp
        .pointer("/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
        .and_then(Value::as_array)
    else {
        return out;
    };

    for section in sections {
        collect_browse_items(section, &mut seen, &mut out, lim);
        if out.len() >= lim {
            return out;
        }
    }

    out
}

fn track_from_responsive_list_renderer(renderer: &Value) -> Option<Track> {
    let title = renderer
        .pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs")
        .and_then(Value::as_array)
        .and_then(|runs| runs_text(runs))?;

    let art =
        best_thumbnail(renderer.pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails"));

    let subtitle = renderer
        .pointer("/flexColumns/1/musicResponsiveListItemFlexColumnRenderer/text/runs")
        .and_then(Value::as_array)
        .map(|runs| subtitle_text_from_runs(runs))
        .filter(|text| !text.is_empty());

    let video_id = first_str(renderer, &[
        "/playlistItemData/videoId",
        "/playButton/playNavigationEndpoint/watchEndpoint/videoId",
        "/navigationEndpoint/watchEndpoint/videoId",
        "/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId",
        "/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/watchEndpoint/videoId",
        "/flexColumns/1/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/watchEndpoint/videoId",
    ])
    .map(|value| value.to_string());

    let runs = renderer
        .pointer("/flexColumns/1/musicResponsiveListItemFlexColumnRenderer/text/runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let segments = split_runs(&runs);
    let artist = segments
        .first()
        .map(|s| s.join(" "))
        .filter(|s| !s.is_empty());
    let duration = segments
        .iter()
        .rev()
        .find_map(|segment| segment.first())
        .and_then(|text| parse_duration(text))
        .or_else(|| {
            renderer
                .pointer(
                    "/fixedColumns/0/musicResponsiveListItemFixedColumnRenderer/text/runs/0/text",
                )
                .and_then(Value::as_str)
                .and_then(parse_duration)
        });

    if let Some(video_id) = video_id {
        let acc = match renderer
            .get("musicItemRendererDisplayPolicy")
            .and_then(Value::as_str)
        {
            Some("MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT") => Some(Acc::Block),
            _ => Some(Acc::Play),
        };

        return Some(Track::new_sc(
            format!("yt:{video_id}"),
            title,
            artist,
            None,
            duration,
            Some(format!("https://music.youtube.com/watch?v={video_id}")),
            art,
            None,
            acc,
        ));
    }

    let browse_id = first_str(renderer, &[
        "/playButton/playNavigationEndpoint/browseEndpoint/browseId",
        "/playButton/playNavigationEndpoint/watchEndpoint/playlistId",
        "/navigationEndpoint/browseEndpoint/browseId",
        "/navigationEndpoint/watchEndpoint/playlistId",
        "/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/browseEndpoint/browseId",
        "/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/watchEndpoint/playlistId",
        "/flexColumns/1/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/browseEndpoint/browseId",
    ])?;

    Some(browse_track(browse_id, title, subtitle.or(artist), art))
}

fn track_from_player(video_id: &str, player: &Value) -> Track {
    let details = player.get("videoDetails").cloned().unwrap_or(Value::Null);
    let title = details
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Unknown title")
        .to_string();
    let artist = details
        .get("author")
        .and_then(Value::as_str)
        .map(|v| v.to_string());
    let dur = details
        .get("lengthSeconds")
        .and_then(Value::as_str)
        .and_then(|v| v.parse::<u64>().ok());
    let art = best_thumbnail(details.pointer("/thumbnail/thumbnails"));
    let acc = if playability_status(player) == Some("OK") {
        Some(Acc::Play)
    } else {
        Some(Acc::Block)
    };

    Track::new_sc(
        format!("yt:{video_id}"),
        title,
        artist,
        None,
        dur,
        Some(format!("https://music.youtube.com/watch?v={video_id}")),
        art,
        None,
        acc,
    )
}

fn parse_home_feed(rsp: &Value, lim: usize) -> Vec<Track> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(sections) = browse_sections(rsp) {
        for section in sections {
            collect_browse_items(section, &mut seen, &mut out, lim);
            if out.len() >= lim {
                return out;
            }
        }
    }

    if out.is_empty() {
        collect_browse_items(rsp, &mut seen, &mut out, lim);
    }

    out
}

fn parse_library_playlists(rsp: &Value, lim: usize) -> Vec<Track> {
    parse_home_feed(rsp, lim)
        .into_iter()
        .filter(|track| track.is_remote_browse())
        .take(lim)
        .collect()
}

fn parse_collection_tracks(rsp: &Value, lim: usize) -> Vec<Track> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let collection_art = browse_page_art(rsp);

    if let Some(contents) = collection_track_contents(rsp) {
        for item in contents {
            if let Some(renderer) = item.get("musicResponsiveListItemRenderer") {
                let mut track = track_from_responsive_list_renderer(renderer);
                if let Some(track) = track.as_mut() {
                    if track.art.is_none() {
                        track.art = collection_art.clone();
                    }
                }
                push_unique_track(&mut out, &mut seen, track, lim);
                if out.len() >= lim {
                    return out;
                }
            }
        }
    }

    if out.is_empty() {
        collect_playable_tracks(rsp, &mut seen, &mut out, lim);
        if let Some(art) = collection_art {
            for track in &mut out {
                if track.art.is_none() {
                    track.art = Some(art.clone());
                }
            }
        }
    }

    out
}

fn collection_track_contents(rsp: &Value) -> Option<&Vec<Value>> {
    rsp.pointer("/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents/0/musicPlaylistShelfRenderer/contents")
        .and_then(Value::as_array)
        .or_else(|| {
            rsp.pointer("/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents/0/musicShelfRenderer/contents")
                .and_then(Value::as_array)
        })
}

fn parse_artist_page(rsp: &Value, lim: usize) -> (String, Vec<Track>) {
    let title = artist_page_title(rsp).unwrap_or_else(|| "Artist".to_string());
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(sections) = browse_sections(rsp) {
        for section in sections {
            let section_title = section_title(section);
            let section_items = section_items(section);
            for item in section_items {
                let mut track = if let Some(renderer) = item.get("musicResponsiveListItemRenderer")
                {
                    track_from_responsive_list_renderer(renderer)
                } else if let Some(renderer) = item.get("musicTwoRowItemRenderer") {
                    item_from_two_row_renderer(renderer)
                } else {
                    None
                };

                if let Some(mut track_value) = track.take() {
                    decorate_artist_item(&mut track_value, &title, section_title.as_deref());
                    push_unique_track(&mut out, &mut seen, Some(track_value), lim);
                    if out.len() >= lim {
                        return (title, out);
                    }
                }
            }
        }
    }

    if out.is_empty() {
        collect_browse_items(rsp, &mut seen, &mut out, lim);
        for track in &mut out {
            decorate_artist_item(track, &title, None);
        }
    }

    (title, out)
}

fn parse_watch_next_tracks(rsp: &Value, current_id: &str, lim: usize) -> Vec<Track> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    seen.insert(current_id.to_string());
    let Some(contents) = rsp
        .pointer("/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs/0/tabRenderer/content/musicQueueRenderer/content/playlistPanelRenderer/contents")
        .and_then(Value::as_array)
    else {
        return out;
    };

    for item in contents {
        push_unique_track(
            &mut out,
            &mut seen,
            track_from_playlist_panel_item(item),
            lim,
        );
        if out.len() >= lim {
            break;
        }
    }

    out
}

fn collect_browse_items(
    node: &Value,
    seen: &mut HashSet<String>,
    out: &mut Vec<Track>,
    lim: usize,
) {
    if out.len() >= lim {
        return;
    }

    match node {
        Value::Object(map) => {
            if let Some(renderer) = map.get("musicResponsiveListItemRenderer") {
                push_unique_track(
                    out,
                    seen,
                    track_from_responsive_list_renderer(renderer),
                    lim,
                );
            }
            if out.len() >= lim {
                return;
            }
            if let Some(renderer) = map.get("musicTwoRowItemRenderer") {
                push_unique_track(out, seen, item_from_two_row_renderer(renderer), lim);
            }
            if out.len() >= lim {
                return;
            }
            for value in map.values() {
                collect_browse_items(value, seen, out, lim);
                if out.len() >= lim {
                    return;
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_browse_items(item, seen, out, lim);
                if out.len() >= lim {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn section_items(section: &Value) -> Vec<&Value> {
    section
        .pointer("/musicShelfRenderer/contents")
        .and_then(Value::as_array)
        .map(|items| items.iter().collect::<Vec<_>>())
        .or_else(|| {
            section
                .pointer("/musicCarouselShelfRenderer/contents")
                .and_then(Value::as_array)
                .map(|items| items.iter().collect::<Vec<_>>())
        })
        .unwrap_or_default()
}

fn section_title(section: &Value) -> Option<String> {
    first_str(section, &[
        "/musicShelfRenderer/title/runs/0/text",
        "/musicCarouselShelfRenderer/header/musicCarouselShelfBasicHeaderRenderer/title/runs/0/text",
        "/musicCarouselShelfRenderer/header/musicCarouselShelfBasicHeaderRenderer/title/text",
    ])
    .map(|value| value.to_string())
}

fn decorate_artist_item(track: &mut Track, artist_name: &str, section: Option<&str>) {
    if track.is_playable_remote() {
        if track.artist.is_none() || track.artist.as_deref() == Some("Unknown") {
            track.artist = Some(artist_name.to_string());
        }
        if let Some(section) = section {
            track.user = Some(section.to_string());
        }
    } else if let Some(section) = section {
        track.artist = Some(format!("{section} • {}", track.who()));
        track.user = Some(artist_name.to_string());
    } else {
        track.user = Some(artist_name.to_string());
    }
}

fn collect_playable_tracks(
    node: &Value,
    seen: &mut HashSet<String>,
    out: &mut Vec<Track>,
    lim: usize,
) {
    if out.len() >= lim {
        return;
    }

    match node {
        Value::Object(map) => {
            if let Some(renderer) = map.get("musicResponsiveListItemRenderer") {
                push_unique_track(
                    out,
                    seen,
                    track_from_responsive_list_renderer(renderer),
                    lim,
                );
            }
            if out.len() >= lim {
                return;
            }
            for value in map.values() {
                collect_playable_tracks(value, seen, out, lim);
                if out.len() >= lim {
                    return;
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_playable_tracks(item, seen, out, lim);
                if out.len() >= lim {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn push_unique_track(
    out: &mut Vec<Track>,
    seen: &mut HashSet<String>,
    track: Option<Track>,
    lim: usize,
) {
    let Some(track) = track else {
        return;
    };
    if out.len() >= lim || !seen.insert(track.id.clone()) {
        return;
    }
    out.push(track);
}

fn append_unique_tracks(out: &mut Vec<Track>, tracks: Vec<Track>, lim: usize) {
    let mut seen = out
        .iter()
        .map(|track| track.id.clone())
        .collect::<HashSet<_>>();
    for track in tracks {
        if out.len() >= lim {
            break;
        }
        if seen.insert(track.id.clone()) {
            out.push(track);
        }
    }
}

fn browse_sections(rsp: &Value) -> Option<&Vec<Value>> {
    rsp.pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
        .and_then(Value::as_array)
        .or_else(|| {
            rsp.pointer("/contents/twoColumnBrowseResultsRenderer/primaryContents/sectionListRenderer/contents")
                .and_then(Value::as_array)
        })
}

fn item_from_two_row_renderer(renderer: &Value) -> Option<Track> {
    let title = renderer
        .pointer("/title/runs")
        .and_then(Value::as_array)
        .and_then(|runs| runs_text(runs))?;
    let art = best_thumbnail(
        renderer
            .pointer("/thumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails")
            .or_else(|| renderer.pointer("/thumbnail/thumbnails")),
    );

    let video_id = first_str(renderer, &[
        "/navigationEndpoint/watchEndpoint/videoId",
        "/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId",
        "/title/runs/0/navigationEndpoint/watchEndpoint/videoId",
        "/subtitle/runs/0/navigationEndpoint/watchEndpoint/videoId",
        "/thumbnailRenderer/musicThumbnailRenderer/thumbnailOverlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId",
    ]);
    if let Some(video_id) = video_id {
        let subtitle = subtitle_text(renderer.pointer("/subtitle/runs"));
        let duration = renderer
            .pointer("/subtitle/runs")
            .and_then(Value::as_array)
            .and_then(|runs| {
                split_runs(runs)
                    .iter()
                    .flatten()
                    .find_map(|text| parse_duration(text))
            });
        return Some(Track::new_sc(
            format!("yt:{video_id}"),
            title,
            subtitle,
            None,
            duration,
            Some(format!("https://music.youtube.com/watch?v={video_id}")),
            art,
            None,
            Some(Acc::Play),
        ));
    }

    let browse_id = first_str(renderer, &[
        "/navigationEndpoint/browseEndpoint/browseId",
        "/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/browseEndpoint/browseId",
        "/navigationEndpoint/watchEndpoint/playlistId",
        "/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/playlistId",
        "/title/runs/0/navigationEndpoint/browseEndpoint/browseId",
    ])?;
    let browse_id = normalize_browse_id(browse_id);
    let subtitle = subtitle_text(renderer.pointer("/subtitle/runs"));

    Some(browse_track(&browse_id, title, subtitle, art))
}

fn track_from_playlist_panel_item(item: &Value) -> Option<Track> {
    let renderer = item
        .pointer("/playlistPanelVideoWrapperRenderer/primaryRenderer")
        .unwrap_or(item);
    let data = renderer.get("playlistPanelVideoRenderer")?;
    if data.get("unplayableText").is_some() {
        return None;
    }

    let video_id = data.get("videoId").and_then(Value::as_str)?.to_string();
    let title = data
        .pointer("/title/runs")
        .and_then(Value::as_array)
        .and_then(|runs| runs_text(runs))?;
    let artist = subtitle_text(data.pointer("/longBylineText/runs"));
    let duration = data
        .pointer("/lengthText/runs/0/text")
        .and_then(Value::as_str)
        .and_then(parse_duration);
    let art = best_thumbnail(data.pointer("/thumbnail/thumbnails"));

    Some(Track::new_sc(
        format!("yt:{video_id}"),
        title,
        artist,
        None,
        duration,
        Some(format!("https://music.youtube.com/watch?v={video_id}")),
        art,
        None,
        Some(Acc::Play),
    ))
}

#[derive(Clone, Debug)]
struct AudioChoice {
    url: String,
    bitrate: u64,
    expires_at: u64,
}

fn pick_audio_stream(player: &Value, ql: Ql) -> Option<AudioChoice> {
    let mut preferred_mp4 = Vec::new();
    let mut he_aac_mp4 = Vec::new();
    let mut mp4_fallback = Vec::new();
    let mut fallback = Vec::new();

    let empty_vec = Vec::new();
    let formats = player
        .pointer("/streamingData/adaptiveFormats")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec)
        .iter()
        .chain(
            player
                .pointer("/streamingData/formats")
                .and_then(Value::as_array)
                .unwrap_or(&empty_vec)
                .iter(),
        );

    for fmt in formats {
        let Some(mime) = fmt.get("mimeType").and_then(Value::as_str) else {
            continue;
        };
        let mime = mime.to_string();
        if !mime.starts_with("audio/") {
            continue;
        }

        let url = extract_stream_url(fmt);
        if url.is_empty() {
            continue;
        }

        let bitrate = fmt
            .get("bitrate")
            .and_then(Value::as_u64)
            .unwrap_or_default();

        let choice = AudioChoice {
            expires_at: stream_expiration(&url),
            url,
            bitrate,
        };

        if mime.starts_with("audio/mp4") && mime.contains("mp4a.40.2") {
            preferred_mp4.push(choice);
        } else if mime.starts_with("audio/mp4") && mime.contains("mp4a.40.5") {
            he_aac_mp4.push(choice);
        } else if mime.starts_with("audio/mp4") || mime.contains("codecs=\"opus\"") {
            mp4_fallback.push(choice);
        } else {
            fallback.push(choice);
        }
    }

    let mut candidates = if !preferred_mp4.is_empty() {
        preferred_mp4
    } else if !he_aac_mp4.is_empty() {
        he_aac_mp4
    } else if !mp4_fallback.is_empty() {
        mp4_fallback
    } else {
        fallback
    };
    if candidates.is_empty() {
        return None;
    }

    candidates.sort_by_key(|choice| choice.bitrate);
    match ql {
        Ql::Low => candidates.first().cloned(),
        Ql::High => candidates.last().cloned(),
        Ql::Med => candidates
            .iter()
            .min_by_key(|choice| choice.bitrate.abs_diff(128_000))
            .cloned(),
    }
}

fn extract_stream_url(fmt: &Value) -> String {
    if let Some(url) = fmt.get("url").and_then(Value::as_str) {
        let url = url.to_string();
        if !url.is_empty() {
            return url;
        }
    }

    if let Some(cipher) = fmt.get("signatureCipher").and_then(Value::as_str) {
        if let Some(url) = decode_cipher_url(cipher) {
            return url;
        }
    }

    if let Some(cipher) = fmt.get("cipher").and_then(Value::as_str) {
        if let Some(url) = decode_cipher_url(cipher) {
            return url;
        }
    }

    String::new()
}

fn decode_cipher_url(cipher: &str) -> Option<String> {
    let mut base_url = String::new();
    let mut signature = None;
    let mut sp = "signature".to_string();

    for pair in cipher.split('&') {
        let decoded = percent_decode_str(pair).decode_utf8_lossy();
        let (key, value) = decoded.split_once('=')?;
        match key {
            "url" => base_url = value.to_string(),
            "s" => signature = Some(value.to_string()),
            "sp" => sp = value.to_string(),
            _ => {}
        }
    }

    if base_url.is_empty() || signature.is_none() {
        return None;
    }

    let signature = signature.unwrap();
    let decrypted = decrypt_signature(&signature)?;

    let separator = if base_url.contains('?') { "&" } else { "?" };
    Some(format!("{}{}{}={}", base_url, separator, sp, decrypted))
}

fn decrypt_signature(sig: &str) -> Option<String> {
    let sig_chars: Vec<char> = sig.chars().collect();
    let len = sig_chars.len();

    if len < 2 {
        return Some(sig.to_string());
    }

    let mut reversed: Vec<char> = sig_chars.clone();
    reversed.reverse();
    let reversed_str: String = reversed.iter().collect();

    if len >= 3 && len <= 4 {
        let mut result = String::new();
        for (i, c) in sig_chars.iter().enumerate() {
            if i % 2 == 0 {
                result.push(*c);
            }
        }
        return Some(result);
    }

    let mut result = sig_chars[2..].to_vec();
    result.push(sig_chars[0]);
    result.push(sig_chars[1]);
    let rotated: String = result.iter().collect();

    if len >= 10 {
        return Some(format!(
            "{}{}{}",
            &rotated[..1],
            &reversed_str[1..len - 1],
            &rotated[len - 1..]
        ));
    }

    Some(format!("{}.{}", reversed_str, &sig[..2]))
}

fn best_thumbnail(node: Option<&Value>) -> Option<String> {
    node.and_then(Value::as_array)
        .and_then(|thumbs| {
            thumbs
                .iter()
                .filter_map(|thumb| {
                    let url = thumb.get("url").and_then(Value::as_str)?;
                    let width = thumb.get("width").and_then(Value::as_u64).unwrap_or(0);
                    let height = thumb.get("height").and_then(Value::as_u64).unwrap_or(0);
                    Some(((width.saturating_mul(height), width.max(height)), url))
                })
                .max_by_key(|((area, edge), _)| (*area, *edge))
                .map(|(_, url)| url)
        })
        .map(upgrade_thumbnail_url)
}

fn browse_track(
    browse_id: &str,
    title: String,
    subtitle: Option<String>,
    art: Option<String>,
) -> Track {
    let browse_id = normalize_browse_id(browse_id);
    Track::new_sc(
        format!("ytb:{browse_id}"),
        title,
        subtitle,
        None,
        None,
        Some(browse_link(&browse_id)),
        art,
        None,
        None,
    )
}

fn runs_text(runs: &[Value]) -> Option<String> {
    let text = runs
        .iter()
        .filter_map(|run| run.get("text").and_then(Value::as_str))
        .collect::<String>()
        .trim()
        .to_string();
    (!text.is_empty()).then_some(text)
}

fn subtitle_text(node: Option<&Value>) -> Option<String> {
    let runs = node.and_then(Value::as_array)?;
    let text = subtitle_text_from_runs(runs);
    (!text.is_empty()).then_some(text)
}

fn subtitle_text_from_runs(runs: &[Value]) -> String {
    split_runs(runs)
        .into_iter()
        .filter_map(|segment| {
            let joined = segment.join(" ").trim().to_string();
            (!joined.is_empty()).then_some(joined)
        })
        .collect::<Vec<_>>()
        .join(" • ")
}

fn first_str<'a>(node: &'a Value, pointers: &[&str]) -> Option<&'a str> {
    pointers
        .iter()
        .find_map(|pointer| node.pointer(pointer).and_then(Value::as_str))
}

fn split_runs(runs: &[Value]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();

    for run in runs {
        let text = run
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();

        if text.is_empty() {
            continue;
        }

        if text == "•" || text.contains("•") {
            if !cur.is_empty() {
                out.push(cur);
                cur = Vec::new();
            }
            continue;
        }

        cur.push(text);
    }

    if !cur.is_empty() {
        out.push(cur);
    }

    out
}

fn parse_duration(text: &str) -> Option<u64> {
    let parts = text
        .split(':')
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;

    match parts.as_slice() {
        [minutes, seconds] => Some(minutes * 60 + seconds),
        [hours, minutes, seconds] => Some(hours * 3600 + minutes * 60 + seconds),
        _ => None,
    }
}

fn normalize_browse_id(raw: &str) -> String {
    let raw = raw.trim().trim_start_matches("ytb:");
    if raw.starts_with("VL")
        || raw.starts_with("MPRE")
        || raw.starts_with("MPLA")
        || raw.starts_with("UC")
        || raw.starts_with("FEmusic_")
    {
        raw.to_string()
    } else {
        format!("VL{raw}")
    }
}

fn browse_link(browse_id: &str) -> String {
    if let Some(playlist_id) = browse_id.strip_prefix("VL") {
        format!("https://music.youtube.com/playlist?list={playlist_id}")
    } else {
        format!("https://music.youtube.com/browse/{browse_id}")
    }
}

fn upgrade_thumbnail_url(url: &str) -> String {
    const GOOGLE_THUMB_EDGE: u32 = 720;
    const YTIMG_THUMB_VARIANT: &str = "sddefault.jpg";

    let mut out = url.to_string();

    if (out.contains("googleusercontent.com") || out.contains("ggpht.com"))
        && out.rsplit_once('=').is_some()
    {
        if let Some((base, _)) = out.rsplit_once('=') {
            return format!("{base}=w{GOOGLE_THUMB_EDGE}-h{GOOGLE_THUMB_EDGE}-l90-rj");
        }
    }

    if out.contains("ytimg.com/vi/") {
        out = out.replace("/default.jpg", &format!("/{YTIMG_THUMB_VARIANT}"));
        out = out.replace("/mqdefault.jpg", &format!("/{YTIMG_THUMB_VARIANT}"));
        out = out.replace("/hqdefault.jpg", &format!("/{YTIMG_THUMB_VARIANT}"));
    }

    out
}

fn parse_search_suggestions(rsp: &Value, lim: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    collect_search_suggestions(rsp, &mut seen, &mut out, lim);
    out
}

fn collect_search_suggestions(
    node: &Value,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
    lim: usize,
) {
    if out.len() >= lim {
        return;
    }

    match node {
        Value::Object(map) => {
            if let Some(text) = map
                .get("searchSuggestionRenderer")
                .and_then(search_suggestion_text)
                .or_else(|| {
                    map.get("historySuggestionRenderer")
                        .and_then(search_suggestion_text)
                })
            {
                if seen.insert(text.clone()) {
                    out.push(text);
                    if out.len() >= lim {
                        return;
                    }
                }
            }
            for value in map.values() {
                collect_search_suggestions(value, seen, out, lim);
                if out.len() >= lim {
                    return;
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_search_suggestions(item, seen, out, lim);
                if out.len() >= lim {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn search_suggestion_text(renderer: &Value) -> Option<String> {
    renderer
        .pointer("/suggestion/runs")
        .and_then(Value::as_array)
        .and_then(|runs| runs_text(runs))
        .or_else(|| {
            renderer
                .pointer("/suggestion/simpleText")
                .and_then(Value::as_str)
                .map(|value| value.trim().to_string())
        })
}

fn is_artist_page(rsp: &Value) -> bool {
    rsp.pointer("/header/musicImmersiveHeaderRenderer")
        .is_some()
}

fn artist_page_title(rsp: &Value) -> Option<String> {
    rsp.pointer("/header/musicImmersiveHeaderRenderer/title/runs")
        .and_then(Value::as_array)
        .and_then(|runs| runs_text(runs))
}

fn browse_page_art(rsp: &Value) -> Option<String> {
    best_thumbnail(
        rsp.pointer(
            "/header/musicResponsiveHeaderRenderer/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails",
        )
        .or_else(|| {
            rsp.pointer(
                "/header/musicDetailHeaderRenderer/thumbnail/croppedSquareThumbnailRenderer/thumbnail/thumbnails",
            )
        })
        .or_else(|| {
            rsp.pointer(
                "/header/musicDetailHeaderRenderer/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails",
            )
        })
        .or_else(|| {
            rsp.pointer(
                "/header/musicEditablePlaylistDetailHeaderRenderer/header/musicResponsiveHeaderRenderer/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails",
            )
        })
        .or_else(|| {
            rsp.pointer(
                "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicResponsiveHeaderRenderer/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails",
            )
        })
        .or_else(|| rsp.pointer("/microformat/microformatDataRenderer/thumbnail/thumbnails")),
    )
}

fn browse_page_title(rsp: &Value) -> Option<String> {
    first_str(rsp, &[
        "/header/musicResponsiveHeaderRenderer/title/runs/0/text",
        "/header/musicDetailHeaderRenderer/title/runs/0/text",
        "/header/musicEditablePlaylistDetailHeaderRenderer/header/musicResponsiveHeaderRenderer/title/runs/0/text",
        "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicResponsiveHeaderRenderer/title/runs/0/text",
    ])
    .map(|value| value.to_string())
}

fn video_duration_secs(player: &Value) -> Option<u64> {
    player
        .pointer("/videoDetails/lengthSeconds")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<u64>().ok())
        .or_else(|| {
            player
                .pointer("/videoDetails/lengthSeconds")
                .and_then(Value::as_u64)
        })
}

fn playability_status(player: &Value) -> Option<&str> {
    player
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
}

fn playability_reason(player: &Value) -> Option<String> {
    player
        .pointer("/playabilityStatus/reason")
        .and_then(Value::as_str)
        .map(|v| v.to_string())
}

fn explain_playability_reason(reason: String, authenticated: bool) -> String {
    if authenticated || !reason.to_ascii_lowercase().contains("not a bot") {
        return reason;
    }

    format!(
        "{reason}. YouTube is blocking guest playback. Import YouTube browser headers with \
         'ytuff auth headers-file headers.json'. On Windows, Chromium browser cookies may \
         also require running YTuff as Administrator before they can be reused automatically."
    )
}

fn stream_expiration(url: &str) -> u64 {
    Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed
                .query_pairs()
                .find(|(key, _)| key == "expire")
                .and_then(|(_, value)| value.parse::<u64>().ok())
        })
        .unwrap_or_else(|| now() + 1800)
}

fn stream_duration_secs(url: &str) -> Option<u64> {
    Url::parse(url).ok().and_then(|parsed| {
        parsed
            .query_pairs()
            .find(|(key, _)| key == "dur")
            .and_then(|(_, value)| value.parse::<f64>().ok())
            .filter(|duration| duration.is_finite() && *duration > 0.0)
            .map(|duration| duration.ceil() as u64)
    })
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn parse_total_len_from_content_range(value: &str) -> Option<u64> {
    value
        .split_once('/')
        .and_then(|(_, total)| total.parse::<u64>().ok())
}

fn parse_cookie_header(raw: &str) -> HashMap<String, String> {
    raw.split(';')
        .filter_map(|part| {
            let part = part.trim();
            let split = part.find('=')?;
            let key = part[..split].trim();
            let value = part[split + 1..].trim();
            (!key.is_empty()).then(|| (key.to_string(), value.to_string()))
        })
        .collect()
}

fn sha1_hex(input: &str) -> String {
    let mut sha1 = Sha1::new();
    sha1.update(input.as_bytes());
    format!("{:x}", sha1.finalize())
}

fn run_text(node: Option<&Value>) -> Option<String> {
    node.and_then(Value::as_array)
        .and_then(|runs| runs.first())
        .and_then(|run| run.get("text"))
        .and_then(Value::as_str)
        .map(|text| text.to_string())
}

pub fn is_soundcloud_url(url: &str) -> bool {
    is_youtube_url(url)
}

pub fn build_auth_link(url: &str) -> String {
    url.to_string()
}

fn is_youtube_url(url: &str) -> bool {
    extract_video_id(url).is_some()
}

fn extract_video_id(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.len() == 11
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
    {
        return Some(trimmed.to_string());
    }

    let parsed = Url::parse(trimmed).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();

    if host.contains("youtu.be") {
        return parsed
            .path_segments()
            .and_then(|mut segments| segments.next())
            .map(|segment| segment.to_string());
    }

    if host.contains("youtube.com") || host.contains("music.youtube.com") {
        if let Some((_, value)) = parsed.query_pairs().find(|(key, _)| key == "v") {
            return Some(value.to_string());
        }

        let segments = parsed.path_segments()?.collect::<Vec<_>>();
        if segments.first().copied() == Some("watch") {
            return None;
        }
        if segments.first().copied() == Some("shorts") && segments.len() > 1 {
            return Some(segments[1].to_string());
        }
        if segments.first().copied() == Some("embed") && segments.len() > 1 {
            return Some(segments[1].to_string());
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::decode_m4a_bytes;

    #[test]
    fn youtube_url_detection() {
        assert!(is_soundcloud_url(
            "https://music.youtube.com/watch?v=JhulBGMA7G4"
        ));
        assert!(is_soundcloud_url("https://youtu.be/JhulBGMA7G4"));
        assert!(is_soundcloud_url("JhulBGMA7G4"));
        assert!(!is_soundcloud_url("https://example.com"));
    }

    #[test]
    fn duration_parser() {
        assert_eq!(parse_duration("3:47"), Some(227));
        assert_eq!(parse_duration("1:02:03"), Some(3723));
        assert_eq!(parse_duration("abc"), None);
    }

    #[test]
    fn duration_falls_back_to_stream_url() {
        assert_eq!(
            stream_duration_secs("https://example.com/videoplayback?dur=153.181&itag=140"),
            Some(154)
        );
        assert_eq!(
            stream_duration_secs("https://example.com/videoplayback?itag=140"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn ytdlp_launcher_captures_stdout() {
        let output = run_ytdlp_command("printf", &["https://audio.example/stream\n".to_string()])
            .expect("launcher should run");
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "https://audio.example/stream\n"
        );
    }

    #[test]
    fn parses_ytdlp_stream_headers() {
        let headers = parse_ytdlp_headers(
            r#"{"User-Agent":"Mozilla/5.0","Referer":"https://www.youtube.com/"}"#,
            &mut None,
        )
        .unwrap();
        assert!(headers.contains(&("User-Agent".to_string(), "Mozilla/5.0".to_string())));
        assert!(headers.contains(&(
            "Referer".to_string(),
            "https://www.youtube.com/".to_string()
        )));
    }

    #[test]
    fn quality_prefers_expected_bitrate() {
        let player = json!({
            "streamingData": {
                "adaptiveFormats": [
                    { "mimeType": "audio/mp4; codecs=\"mp4a.40.5\"", "url": "https://example.com/a?expire=10", "bitrate": 50000 },
                    { "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "url": "https://example.com/b?expire=10", "bitrate": 128000 },
                    { "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "url": "https://example.com/c?expire=10", "bitrate": 192000 }
                ]
            }
        });

        assert_eq!(
            pick_audio_stream(&player, Ql::Low).unwrap().url,
            "https://example.com/b?expire=10"
        );
        assert_eq!(
            pick_audio_stream(&player, Ql::Med).unwrap().url,
            "https://example.com/b?expire=10"
        );
        assert_eq!(
            pick_audio_stream(&player, Ql::High).unwrap().url,
            "https://example.com/c?expire=10"
        );
    }

    #[test]
    fn quality_falls_back_to_he_aac_when_needed() {
        let player = json!({
            "streamingData": {
                "adaptiveFormats": [
                    { "mimeType": "audio/mp4; codecs=\"mp4a.40.5\"", "url": "https://example.com/a?expire=10", "bitrate": 50000 },
                    { "mimeType": "audio/mp4; codecs=\"mp4a.40.5\"", "url": "https://example.com/b?expire=10", "bitrate": 96000 },
                    { "mimeType": "audio/webm; codecs=\"opus\"", "url": "https://example.com/c?expire=10", "bitrate": 128000 }
                ]
            }
        });

        assert_eq!(
            pick_audio_stream(&player, Ql::Low).unwrap().url,
            "https://example.com/a?expire=10"
        );
        assert_eq!(
            pick_audio_stream(&player, Ql::Med).unwrap().url,
            "https://example.com/b?expire=10"
        );
        assert_eq!(
            pick_audio_stream(&player, Ql::High).unwrap().url,
            "https://example.com/b?expire=10"
        );
    }

    #[test]
    fn parse_total_length_from_range_header() {
        assert_eq!(
            parse_total_len_from_content_range("bytes 0-1023/2048"),
            Some(2048)
        );
        assert_eq!(
            parse_total_len_from_content_range("bytes */2048"),
            Some(2048)
        );
        assert_eq!(parse_total_len_from_content_range("invalid"), None);
    }

    #[test]
    fn thumbnail_upgrade_prefers_moderate_google_images() {
        let url = "https://lh3.googleusercontent.com/abc=w120-h120-l90-rj";
        assert_eq!(
            upgrade_thumbnail_url(url),
            "https://lh3.googleusercontent.com/abc=w720-h720-l90-rj"
        );
    }

    #[test]
    fn thumbnail_upgrade_prefers_moderate_ytimg() {
        let url = "https://i.ytimg.com/vi/xyz/hqdefault.jpg";
        assert_eq!(
            upgrade_thumbnail_url(url),
            "https://i.ytimg.com/vi/xyz/sddefault.jpg"
        );
    }

    #[test]
    fn artist_browse_ids_are_not_rewritten() {
        assert_eq!(
            normalize_browse_id("UCmMUZbaYdNH0bEd1PAlAqsA"),
            "UCmMUZbaYdNH0bEd1PAlAqsA"
        );
    }

    #[test]
    fn parses_search_suggestions_from_renderer() {
        let rsp = json!({
            "contents": [
                {
                    "searchSuggestionRenderer": {
                        "suggestion": {
                            "runs": [
                                { "text": "fade" },
                                { "text": "d alan walker" }
                            ]
                        }
                    }
                },
                {
                    "historySuggestionRenderer": {
                        "suggestion": {
                            "simpleText": "faded remix"
                        }
                    }
                }
            ]
        });

        assert_eq!(
            parse_search_suggestions(&rsp, 8),
            vec!["faded alan walker".to_string(), "faded remix".to_string()]
        );
    }

    #[test]
    fn collection_tracks_use_album_cover_from_music_shelf() {
        let rsp = json!({
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "secondaryContents": {
                        "sectionListRenderer": {
                            "contents": [
                                {
                                    "musicShelfRenderer": {
                                        "contents": [
                                            {
                                                "musicResponsiveListItemRenderer": {
                                                    "flexColumns": [
                                                        {
                                                            "musicResponsiveListItemFlexColumnRenderer": {
                                                                "text": {
                                                                    "runs": [
                                                                        {
                                                                            "text": "Welcome To New York",
                                                                            "navigationEndpoint": {
                                                                                "watchEndpoint": {
                                                                                    "videoId": "FsGdznlfE2U"
                                                                                }
                                                                            }
                                                                        }
                                                                    ]
                                                                }
                                                            }
                                                        },
                                                        {
                                                            "musicResponsiveListItemFlexColumnRenderer": {
                                                                "text": {
                                                                    "runs": [
                                                                        { "text": "Taylor Swift" }
                                                                    ]
                                                                }
                                                            }
                                                        }
                                                    ],
                                                    "fixedColumns": [
                                                        {
                                                            "musicResponsiveListItemFixedColumnRenderer": {
                                                                "text": {
                                                                    "runs": [
                                                                        { "text": "3:33" }
                                                                    ]
                                                                }
                                                            }
                                                        }
                                                    ]
                                                }
                                            }
                                        ]
                                    }
                                }
                            ]
                        }
                    },
                    "tabs": [
                        {
                            "tabRenderer": {
                                "content": {
                                    "sectionListRenderer": {
                                        "contents": [
                                            {
                                                "musicResponsiveHeaderRenderer": {
                                                    "thumbnail": {
                                                        "musicThumbnailRenderer": {
                                                            "thumbnail": {
                                                                "thumbnails": [
                                                                    {
                                                                        "url": "https://lh3.googleusercontent.com/abc=w120-h120-l90-rj",
                                                                        "width": 120,
                                                                        "height": 120
                                                                    }
                                                                ]
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        ]
                                    }
                                }
                            }
                        }
                    ]
                }
            }
        });

        let tracks = parse_collection_tracks(&rsp, 16);

        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0].art.as_deref(),
            Some("https://lh3.googleusercontent.com/abc=w720-h720-l90-rj")
        );
    }

    #[test]
    fn collection_tracks_prefer_direct_thumbnail_when_present() {
        let rsp = json!({
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "secondaryContents": {
                        "sectionListRenderer": {
                            "contents": [
                                {
                                    "musicPlaylistShelfRenderer": {
                                        "contents": [
                                            {
                                                "musicResponsiveListItemRenderer": {
                                                    "thumbnail": {
                                                        "musicThumbnailRenderer": {
                                                            "thumbnail": {
                                                                "thumbnails": [
                                                                    {
                                                                        "url": "https://lh3.googleusercontent.com/track=w120-h120-l90-rj",
                                                                        "width": 120,
                                                                        "height": 120
                                                                    }
                                                                ]
                                                            }
                                                        }
                                                    },
                                                    "flexColumns": [
                                                        {
                                                            "musicResponsiveListItemFlexColumnRenderer": {
                                                                "text": {
                                                                    "runs": [
                                                                        {
                                                                            "text": "Track",
                                                                            "navigationEndpoint": {
                                                                                "watchEndpoint": {
                                                                                    "videoId": "video1234567"
                                                                                }
                                                                            }
                                                                        }
                                                                    ]
                                                                }
                                                            }
                                                        },
                                                        {
                                                            "musicResponsiveListItemFlexColumnRenderer": {
                                                                "text": {
                                                                    "runs": [
                                                                        { "text": "Artist" }
                                                                    ]
                                                                }
                                                            }
                                                        }
                                                    ]
                                                }
                                            }
                                        ]
                                    }
                                }
                            ]
                        }
                    },
                    "tabs": [
                        {
                            "tabRenderer": {
                                "content": {
                                    "sectionListRenderer": {
                                        "contents": [
                                            {
                                                "musicResponsiveHeaderRenderer": {
                                                    "thumbnail": {
                                                        "musicThumbnailRenderer": {
                                                            "thumbnail": {
                                                                "thumbnails": [
                                                                    {
                                                                        "url": "https://lh3.googleusercontent.com/album=w120-h120-l90-rj",
                                                                        "width": 120,
                                                                        "height": 120
                                                                    }
                                                                ]
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        ]
                                    }
                                }
                            }
                        }
                    ]
                }
            }
        });

        let tracks = parse_collection_tracks(&rsp, 16);

        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0].art.as_deref(),
            Some("https://lh3.googleusercontent.com/track=w720-h720-l90-rj")
        );
    }

    #[test]
    #[ignore = "live network smoke test for YouTube playback decoding"]
    fn live_mp4_decode_smoke() {
        let client = YouTubeClient::new(Ql::Low);
        let track = client
            .resolve("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
            .expect("resolve should succeed")
            .expect("video should resolve");
        let stream = client.stream(&track).expect("stream should resolve");
        let bytes = client
            .download_stream(&stream)
            .expect("stream should download");
        let (_, _, samples) = decode_m4a_bytes(bytes).expect("returned bytes should decode");

        assert!(samples.len() >= 64, "decoder should yield samples");
    }

    #[cfg(unix)]
    fn install_fake_ytdlp(
        bin_dir: &std::path::Path,
        sleep_secs: u64,
        counter_path: &std::path::Path,
    ) {
        use std::os::unix::fs::PermissionsExt;

        let script = bin_dir.join("yt-dlp");
        let body = format!(
            "#!/bin/sh\ncounter=\"{counter}\"\nsleep_secs=\"{sleep}\"\necho 1 >> \"$counter\"\nsleep \"$sleep_secs\"\necho \"https://example.com/audio?expire=9999999999&dur=120\"\necho '{{\"User-Agent\":\"test\",\"Referer\":\"https://www.youtube.com/\"}}'\n",
            counter = counter_path.display(),
            sleep = sleep_secs,
        );
        fs::write(&script, body).expect("write fake yt-dlp");
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }

    #[cfg(unix)]
    fn with_fake_ytdlp_path<R>(bin_dir: &std::path::Path, f: impl FnOnce() -> R) -> R {
        static PATH_LOCK: Mutex<()> = Mutex::new(());
        let _guard = PATH_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let old_path = std::env::var_os("PATH");
        let old_native = std::env::var_os("YTUFF_NATIVE_ONLY");
        let old_force = std::env::var_os("YTUFF_FORCE_YTDLP");
        let mut new_path = bin_dir.display().to_string();
        if let Some(old) = old_path.as_ref() {
            new_path.push(':');
            new_path.push_str(&old.to_string_lossy());
        }
        std::env::remove_var("YTUFF_NATIVE_ONLY");
        std::env::set_var("PATH", &new_path);
        std::env::set_var("YTUFF_FORCE_YTDLP", "1");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        match old_path {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
        if let Some(value) = old_native {
            std::env::set_var("YTUFF_NATIVE_ONLY", value);
        }
        match old_force {
            Some(value) => std::env::set_var("YTUFF_FORCE_YTDLP", value),
            None => std::env::remove_var("YTUFF_FORCE_YTDLP"),
        }
        match result {
            Ok(value) => value,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    #[cfg(unix)]
    fn test_track(id: &str) -> Track {
        Track::new_sc(
            id.to_string(),
            "Test".to_string(),
            Some("Artist".to_string()),
            None,
            Some(120),
            None,
            None,
            None,
            None,
        )
    }

    #[test]
    fn session_update_excludes_cache_readers_until_invalidation() {
        let client = YouTubeClient::new(Ql::Low);
        client.apply_session(Some("SID=first".into()), None);
        let old = lock(&client.session).clone().native_stream(
            LegacyStreamPlaybackClient::Web,
            AudioChoice {
                url: "https://example.com/old".into(),
                bitrate: 128000,
                expires_at: now() + 3600,
            },
            None,
        );
        client.insert_stream_cache_for_test("yt:old", old);
        assert!(client
            .cached_stream("yt:old")
            .unwrap()
            .download_cookie
            .is_some());
        client.update_session(|session| {
            session.cookie_header = Some("SID=second".into());
            // Probe the exact transition instead of trying to hit it with a sleep.
            assert!(client.stream_cache.try_lock().is_err());
            assert!(client.audio_cache.try_lock().is_err());
            assert!(client.inflight.try_lock().is_err());
            true
        });
        assert!(client.cached_stream("yt:old").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn ytdlp_cookie_file_omits_malformed_records_and_preserves_valid_pairs() {
        let client = YouTubeClient::new(Ql::Low);
        client.apply_session(
            Some("SID=bad\n\"continuation; bad\tname=value; PREF=ok".into()),
            None,
        );
        let dir = tempfile::tempdir().unwrap();
        install_fake_ytdlp(dir.path(), 0, &dir.path().join("count"));
        fs::write(dir.path().join("yt-dlp"), r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
    if [ "$1" = --cookies ]; then
        expected=$(printf '# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t2147483647\tPREF\tok')
        if [ "$(cat "$2")" = "$expected" ]; then
            echo https://example.com/clean
        fi
        exit 0
    fi
    shift
done
"#).unwrap();
        let stream = with_fake_ytdlp_path(dir.path(), || {
            client.stream(&test_track("yt:records")).unwrap()
        });
        assert_eq!(stream.url, "https://example.com/clean");
        client.apply_session(Some("SID=bad\r\n\"continuation".into()), None);
        let session = lock(&client.session).clone();
        assert!(session.write_ytdlp_cookie_file().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn malformed_explicit_ytdlp_cookie_allows_public_download_without_credentials() {
        use std::io::{BufRead, BufReader};
        let mut client = YouTubeClient::new(Ql::Low);
        client.media_http = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        client.apply_session(Some("SID=private".into()), None);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        install_fake_ytdlp(dir.path(), 0, &dir.path().join("count"));
        let headers = json!({"Cookie": "SID=bad\nvalue", "User-Agent": "test"});
        fs::write(
            dir.path().join("yt-dlp"),
            format!(
                "#!/bin/sh\necho http://{}/audio\nprintf '%s\\n' '{}'\n",
                listener.local_addr().unwrap(),
                headers
            ),
        )
        .unwrap();
        let stream = with_fake_ytdlp_path(dir.path(), || {
            client.stream(&test_track("yt:public")).unwrap()
        });
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            for line in BufReader::new(&socket)
                .lines()
                .map(Result::unwrap)
                .take_while(|line| !line.is_empty())
            {
                assert!(!line.to_ascii_lowercase().starts_with("cookie:"));
            }
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
            )
            .unwrap();
        });
        assert_eq!(client.download_stream(&stream).unwrap(), b"ok");
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn non_string_ytdlp_cookie_never_falls_back_to_account_credentials() {
        let client = YouTubeClient::new(Ql::Low);
        client.apply_session(Some("SID=private".into()), None);
        let dir = tempfile::tempdir().unwrap();
        install_fake_ytdlp(dir.path(), 0, &dir.path().join("count"));
        with_fake_ytdlp_path(dir.path(), || {
            for (index, headers) in [
                json!({"Cookie": null, "User-Agent": "test"}),
                json!({"cOoKiE": null}),
                json!({"Cookie": false}),
                json!({"Cookie": 42}),
                json!({"Cookie": ["SID=other"]}),
                json!({"Cookie": {"SID": "other"}}),
            ]
            .into_iter()
            .enumerate()
            {
                fs::write(
                    dir.path().join("yt-dlp"),
                    format!(
                        "#!/bin/sh\necho https://example.com/audio\nprintf '%s\\n' '{}'\n",
                        headers
                    ),
                )
                .unwrap();
                let stream = client
                    .stream(&test_track(&format!("yt:nonstring{index}")))
                    .unwrap();
                let request = client.media_request(&stream).unwrap().build().unwrap();
                assert!(!request.headers().contains_key("Cookie"), "{headers}");
                assert!(stream
                    .headers
                    .iter()
                    .all(|(name, _)| !name.eq_ignore_ascii_case("cookie")));
                if index == 0 {
                    assert_eq!(request.headers()["User-Agent"], "test");
                }
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn stale_download_retry_joins_refresh_and_preserves_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("count");
        install_fake_ytdlp(dir.path(), 0, &counter);
        with_fake_ytdlp_path(dir.path(), || {
            let client = Arc::new(YouTubeClient::new(Ql::Low));
            let track = test_track("yt:staleretry");
            let old = client.stream(&track).unwrap();
            // Keep the refresh blocked until the second retry has joined its slot.
            fs::write(
                dir.path().join("yt-dlp"),
                r#"#!/bin/sh
dir=$(dirname "$0")
echo 1 >> "$dir/count"
while [ -d "$dir" ] && [ ! -f "$dir/release" ]; do sleep 0.01; done
echo 'https://example.com/audio?expire=9999999999&dur=120'
"#,
            )
            .unwrap();
            let retry = || {
                let client = Arc::clone(&client);
                let track = track.clone();
                let old = old.clone();
                std::thread::spawn(move || client.retry_failed_download(&track, &old).unwrap())
            };
            let refresh = retry();
            let deadline = Instant::now() + Duration::from_secs(5);
            while fs::read_to_string(&counter).unwrap().lines().count() < 2 {
                assert!(
                    !refresh.is_finished() && Instant::now() < deadline,
                    "refresh never started"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            let slot = lock(&client.inflight).get("staleretry").unwrap().clone();
            let before = Arc::strong_count(&slot);
            let waiter = retry();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Arc::strong_count(&slot) == before
                && !waiter.is_finished()
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            let overlapped = Arc::strong_count(&slot) > before && !refresh.is_finished();
            fs::write(dir.path().join("release"), "").unwrap();
            let joined = waiter.join().unwrap();
            let replacement = refresh.join().unwrap();
            assert!(overlapped, "second retry never joined the blocked refresh");
            assert_eq!(old.url, replacement.url);
            assert!(!Arc::ptr_eq(&replacement.resolution, &old.resolution));
            assert!(Arc::ptr_eq(&joined.resolution, &replacement.resolution));
            let late = client.retry_failed_download(&track, &old).unwrap();
            assert!(Arc::ptr_eq(&late.resolution, &replacement.resolution));
            assert_eq!(fs::read_to_string(counter).unwrap().lines().count(), 2);
        });
    }

    #[cfg(unix)]
    #[test]
    fn invalid_cookie_does_not_discard_playable_ytdlp_url() {
        let client = YouTubeClient::new(Ql::Low);
        client.apply_session(Some("SID=bad\x7fvalue".into()), None);
        let dir = tempfile::tempdir().unwrap();
        install_fake_ytdlp(dir.path(), 0, &dir.path().join("count"));
        let stream =
            with_fake_ytdlp_path(dir.path(), || client.stream(&test_track("yt:odd")).unwrap());
        assert!(stream.url.starts_with("https://example.com/audio"));
        let err = client.download_stream(&stream).unwrap_err();
        assert!(err.to_string().contains("Invalid YouTube download cookie"));
    }

    #[cfg(unix)]
    #[test]
    fn ytdlp_missing_headers_and_explicit_cookies_stay_out_of_playback_headers() {
        let client = YouTubeClient::new(Ql::Low);
        client.apply_session(Some("SID=stored".into()), None);
        let dir = tempfile::tempdir().unwrap();
        install_fake_ytdlp(dir.path(), 0, &dir.path().join("count"));
        with_fake_ytdlp_path(dir.path(), || {
            for (id, extra, expected) in [
                ("yt:noheaders", "", "SID=stored"),
                (
                    "yt:explicit",
                    r#"{"cOoKiE":"SID=explicit","User-Agent":"test"}"#,
                    "SID=explicit",
                ),
            ] {
                fs::write(
                    dir.path().join("yt-dlp"),
                    format!("#!/bin/sh\necho https://example.com/audio\necho '{extra}'\n"),
                )
                .unwrap();
                let stream = client.stream(&test_track(id)).unwrap();
                assert!(stream
                    .headers
                    .iter()
                    .all(|(name, _)| !name.eq_ignore_ascii_case("cookie")));
                let request = client.media_request(&stream).unwrap().build().unwrap();
                assert_eq!(request.headers()["Cookie"], expected);
                assert!(request.headers()["Cookie"].is_sensitive());
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn native_validation_and_download_send_the_same_private_cookie() {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = YouTubeClient::new(Ql::Low);
        client.media_http = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        client.apply_session(Some("SID=native".into()), None);
        let session = lock(&client.session).clone();
        let stream = session.native_stream(
            LegacyStreamPlaybackClient::Web,
            AudioChoice {
                url: format!("http://{}/audio", listener.local_addr().unwrap()),
                bitrate: 128000,
                expires_at: now() + 3600,
            },
            None,
        );
        assert!(stream
            .headers
            .iter()
            .all(|(name, _)| !name.eq_ignore_ascii_case("cookie")));
        let server = std::thread::spawn(move || {
            for validation in [true, false] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let headers = BufReader::new(&socket)
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>();
                assert!(headers
                    .iter()
                    .any(|line| line.eq_ignore_ascii_case("cookie: SID=native")));
                assert_eq!(
                    headers
                        .iter()
                        .any(|line| line.eq_ignore_ascii_case("range: bytes=0-0")),
                    validation
                );
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                )
                .unwrap();
            }
        });
        client.validate_stream_url(&stream).unwrap();
        client.insert_stream_cache_for_test("yt:native", stream);
        let resolved = client.stream(&test_track("yt:native")).unwrap();
        assert_eq!(client.download_stream(&resolved).unwrap(), b"ok");
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn download_keeps_resolved_cookie_across_ranges_and_full_retry() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let mut client = YouTubeClient::new(Ql::Low);
        client.media_http = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let client = Arc::new(client);
        client.apply_session(Some("SID=first".into()), None);
        let dir = tempfile::tempdir().unwrap();
        install_fake_ytdlp(dir.path(), 0, &dir.path().join("count"));
        let track = test_track("yt:download");
        with_fake_ytdlp_path(dir.path(), || client.stream(&track).unwrap());
        let mut stream = client.stream(&track).unwrap();
        assert!(!stream
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("cookie")));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        stream.url = format!("http://{}/audio", listener.local_addr().unwrap());
        let server_client = Arc::clone(&client);
        let server = std::thread::spawn(move || {
            let responses = [
                ("206 Partial Content", "Content-Range: bytes 0-0/2\r\n", "a"),
                ("500 Internal Server Error", "", ""),
                ("200 OK", "", "ab"),
            ];
            for (i, (status, extra, body)) in responses.into_iter().enumerate() {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let headers = BufReader::new(&socket)
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>();
                assert!(headers
                    .iter()
                    .any(|line| line.eq_ignore_ascii_case("cookie: SID=first")));
                assert_eq!(
                    headers
                        .iter()
                        .any(|line| line.to_ascii_lowercase().starts_with("range:")),
                    i < 2
                );
                if i == 0 {
                    server_client.apply_session(Some("SID=second".into()), None);
                }
                write!(socket, "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        assert_eq!(client.download_stream(&stream).unwrap(), b"ab");
        server.join().unwrap();
    }

    #[test]
    fn autoplay_keeps_visitor_and_credentials_together_across_account_switch() {
        let client = YouTubeClient::new(Ql::Low);
        client.apply_session(Some("SID=first".into()), Some("1".into()));
        lock(&client.session).visitor_data = Some("visitor-first".into());
        let session = lock(&client.session).clone();
        let visitor = client.visitor_for_session(&session).unwrap();

        // Switch accounts between visitor lookup and request construction.
        client.apply_session(Some("SID=second".into()), Some("2".into()));
        let request = client
            .build_web_remix_request("next", json!({}), &session, &visitor)
            .build()
            .unwrap();
        assert_eq!(request.headers()["Cookie"], "SID=first");
        assert_eq!(request.headers()["X-Goog-AuthUser"], "1");
        assert_eq!(request.headers()["X-Goog-Visitor-Id"], "visitor-first");
        let body: Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(body["context"]["client"]["visitorData"], "visitor-first");
    }

    #[cfg(unix)]
    #[test]
    fn account_switch_stops_stale_native_and_fallback_attempts() {
        let client = YouTubeClient::new(Ql::Low);
        client.apply_session(Some("DATASYNC_ID=first".into()), Some("1".into()));
        let original = lock(&client.session).clone();
        client.apply_session(Some("DATASYNC_ID=second".into()), Some("2".into()));

        // A request built from the original snapshot cannot pick up the new account.
        let request = original
            .with_stream_player_auth(client.http.post("https://example.com/player"), true)
            .build()
            .unwrap();
        assert_eq!(original.stream_data_sync_id().as_deref(), Some("first"));
        assert_eq!(request.headers()["Cookie"], "DATASYNC_ID=first");
        assert_eq!(request.headers()["X-Goog-AuthUser"], "1");
        let err = client
            .resolve_stream_with_legacy_pipeline("test", &original)
            .err()
            .unwrap();
        assert!(err.to_string().contains("session changed"));

        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("count");
        install_fake_ytdlp(dir.path(), 0, &counter);
        with_fake_ytdlp_path(dir.path(), || {
            let err = client
                .resolve_stream_with_ytdlp("test", &original)
                .err()
                .unwrap();
            assert!(err.to_string().contains("session changed"));
            assert!(!counter.exists(), "stale session launched yt-dlp");
        });
    }

    #[test]
    fn overlapping_cookie_files_have_independent_lifetimes() {
        let client = YouTubeClient::new(Ql::Low);
        client.set_cookie_header(Some("SID=test".into()));
        let session = lock(&client.session).clone();
        let first = session.write_ytdlp_cookie_file().unwrap().unwrap();
        let second = session.write_ytdlp_cookie_file().unwrap().unwrap();
        let path = first.path().to_owned();
        assert_ne!(path, second.path());
        drop(first);
        assert!(!path.exists());
        assert!(fs::read_to_string(second.path())
            .unwrap()
            .contains("SID\ttest"));
    }

    #[cfg(unix)]
    #[test]
    fn cached_playback_starts_during_slow_ytdlp_prefetch() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let counter = dir.join("count");
        install_fake_ytdlp(dir, 20, &counter);
        // Emit a stereo pair of little-endian f32 samples without network or audio hardware.
        let ffmpeg = dir.join("ffmpeg");
        fs::write(
            &ffmpeg,
            r"#!/bin/sh
printf '\000\000\000\077\000\000\000\077'
",
        )
        .unwrap();
        fs::set_permissions(ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();

        with_fake_ytdlp_path(dir, || {
            std::env::remove_var("YTUFF_FORCE_YTDLP");
            let mut client = YouTubeClient::new(Ql::Low);
            client.fail_native = true;
            let client = Arc::new(client);
            let cached_track = test_track("yt:cachedtrack");
            client.insert_stream_cache_for_test(
                &cached_track.id,
                CachedStream {
                    url: "https://example.com/cached?expire=9999999999&dur=90".to_string(),
                    expires_at: now() + 3600,
                    duration_secs: Some(90),
                    download_cookie: None,
                    resolution: Arc::new(()),
                    headers: vec![("User-Agent".to_string(), "test".to_string())],
                },
            );

            let slow_client = Arc::clone(&client);
            let slow = std::thread::spawn(move || {
                crate::playback::prefetch_remote_track_bytes(
                    &slow_client,
                    test_track("yt:slowtrack"),
                );
            });

            let deadline = Instant::now() + Duration::from_secs(5);
            while !counter.exists() {
                assert!(
                    !slow.is_finished() && Instant::now() < deadline,
                    "yt-dlp never started"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let started = Instant::now();
            let sample = crate::playback::first_remote_sample(&client, &cached_track).unwrap();
            let elapsed = started.elapsed();
            let overlapped = !slow.is_finished();
            slow.join().unwrap();
            assert!(
                client.cached_stream("yt:slowtrack").is_some(),
                "prefetch failed"
            );
            assert!(overlapped);
            assert_eq!(sample, 0.5);
            assert!(
                elapsed < Duration::from_secs(1),
                "first sample took {elapsed:?}"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_stream_calls_dedupe_ytdlp_resolution() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let counter = dir.join("count");
        install_fake_ytdlp(dir, 1, &counter);

        with_fake_ytdlp_path(dir, || {
            let client = Arc::new(YouTubeClient::new(Ql::Low));
            let track = test_track("yt:dedupe");
            let left = {
                let client = Arc::clone(&client);
                let track = track.clone();
                std::thread::spawn(move || client.stream(&track))
            };
            let right = {
                let client = Arc::clone(&client);
                let track = test_track("sc:dedupe");
                std::thread::spawn(move || client.stream(&track))
            };

            let left = left.join().expect("left thread").expect("left stream");
            let right = right.join().expect("right thread").expect("right stream");
            assert_eq!(left.url, right.url);

            let count = fs::read_to_string(&counter).unwrap().lines().count();
            assert_eq!(count, 1, "expected a single yt-dlp invocation");
            assert!(client.cached_stream("dedupe").is_some());
            client.invalidate_stream("sc:dedupe");
            assert!(client.cached_stream(&track.id).is_none());
        });
    }

    #[cfg(unix)]
    #[test]
    fn immediate_retry_after_failure_starts_before_leader_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("count");
        install_fake_ytdlp(dir.path(), 0, &counter);
        with_fake_ytdlp_path(dir.path(), || {
            let client = YouTubeClient::new(Ql::Low);
            let slot = Arc::new(InFlightResolve {
                generation: client.session_generation(),
                result: Mutex::new(None),
                cv: Condvar::new(),
                waiter_entered: Default::default(),
            });
            lock(&client.inflight).insert("retry".into(), Arc::clone(&slot));
            // Publish directly to exercise the interval before the leader's guard drops.
            client
                .publish_resolution("retry", &slot, Err(anyhow!("first attempt failed")))
                .unwrap_err();
            assert!(
                matches!(&*lock(&slot.result), Some(Err(message)) if message == "first attempt failed")
            );
            assert!(!lock(&client.inflight).contains_key("retry"));
            client
                .stream(&test_track("yt:retry"))
                .expect("retry should start a fresh resolution");
            assert_eq!(fs::read_to_string(counter).unwrap().lines().count(), 1);
        });
    }

    #[cfg(unix)]
    #[test]
    fn failed_inflight_resolve_notifies_waiter_and_allows_retry() {
        check_failed_resolution_with_waiters(1);
    }

    #[cfg(unix)]
    #[test]
    fn failed_resolution_wakes_all_joined_waiters_before_retry() {
        check_failed_resolution_with_waiters(3);
    }

    #[cfg(unix)]
    fn check_failed_resolution_with_waiters(waiters: usize) {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        // A failed yt-dlp command also tries both Python launchers.
        for launcher in ["python", "py"] {
            let path = dir.join(launcher);
            fs::write(&path, "#!/bin/sh\necho stub-launcher >&2\nexit 1\n").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let counter = dir.join("count");
        let script = dir.join("yt-dlp");
        // The leader cannot fail until every waiter has joined its slot.
        let body = r#"#!/bin/sh
dir=$(dirname "$0")
echo 1 >> "$dir/count"
if [ ! -f "$dir/release" ]; then
    touch "$dir/started"
    while [ -d "$dir" ] && [ ! -f "$dir/release" ]; do sleep 0.01; done
    echo "simulated failure" >&2
    exit 1
fi
echo "https://example.com/recovered?expire=9999999999&dur=120"
echo '{"User-Agent":"test","Referer":"https://www.youtube.com/"}'
"#;
        fs::write(&script, body).expect("write fake yt-dlp");
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();

        with_fake_ytdlp_path(dir, || {
            let client = Arc::new(YouTubeClient::new(Ql::Low));
            let track = test_track("yt:failretry");
            let resolve = || {
                let client = Arc::clone(&client);
                let track = track.clone();
                std::thread::spawn(move || client.stream(&track))
            };
            let leader = resolve();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !dir.join("started").exists() {
                assert!(
                    !leader.is_finished() && Instant::now() < deadline,
                    "leader never started"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            let slot = lock(&client.inflight).get("failretry").unwrap().clone();
            let (entered, waiting) = std::sync::mpsc::channel();
            slot.waiter_entered.set(entered).unwrap();
            let followers: Vec<_> = (0..waiters).map(|_| resolve()).collect();
            let joined = (0..waiters).all(|_| waiting.recv_timeout(Duration::from_secs(5)).is_ok());
            fs::write(dir.join("release"), "").unwrap();
            assert!(joined, "waiters did not enter the blocked resolution");

            let threads: Vec<_> = std::iter::once(leader).chain(followers).collect();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !threads.iter().all(|thread| thread.is_finished()) {
                if Instant::now() >= deadline {
                    slot.cv.notify_all();
                    panic!("resolution did not wake every waiter");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            for thread in threads {
                let err = thread.join().unwrap().unwrap_err();
                let message = format!("{err:#}");
                assert!(message.contains("simulated failure"));
                assert_eq!(message.matches("stub-launcher").count(), 2, "{message}");
            }

            let retried = client
                .stream(&track)
                .expect("subsequent call should retry and succeed");
            assert!(retried.url.contains("recovered"));
            assert_eq!(fs::read_to_string(&counter).unwrap().lines().count(), 2);
        });
    }

    #[cfg(unix)]
    #[test]
    fn logout_retries_inflight_stream() {
        check_session_change_retries_inflight_stream(None);
    }

    #[cfg(unix)]
    #[test]
    fn account_switch_retries_inflight_stream() {
        check_session_change_retries_inflight_stream(Some("SID=new"));
    }

    #[cfg(unix)]
    fn check_session_change_retries_inflight_stream(new_cookie: Option<&str>) {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("count");
        install_fake_ytdlp(dir.path(), 1, &counter);

        with_fake_ytdlp_path(dir.path(), || {
            let client = Arc::new(YouTubeClient::new(Ql::Low));
            client.apply_session(Some("SID=old".into()), None);
            let track = test_track("yt:logoutinflight");
            let resolve = || {
                let client = Arc::clone(&client);
                let track = track.clone();
                std::thread::spawn(move || client.stream(&track))
            };
            let leader = resolve();
            let waiter = resolve();
            let deadline = Instant::now() + Duration::from_secs(5);
            // The map, leader and guard own three references before a waiter joins.
            while !counter.exists()
                || !lock(&client.inflight)
                    .get("logoutinflight")
                    .is_some_and(|slot| Arc::strong_count(slot) >= 4)
            {
                assert!(Instant::now() < deadline, "waiter never joined prefetch");
                std::thread::sleep(Duration::from_millis(5));
            }
            client.apply_session(new_cookie.map(str::to_string), None);
            let [left, right] = [leader, waiter].map(|thread| {
                thread
                    .join()
                    .unwrap()
                    .expect("session change should retry the stream")
            });
            for stream in [&left, &right] {
                let cookie = stream.download_cookie.as_ref().map(|c| c.0.as_str());
                assert_eq!(cookie, new_cookie, "stream came from the old session");
            }
            assert!(Arc::ptr_eq(&left.resolution, &right.resolution));
            let cached = client.cached_stream(&track.id).unwrap();
            assert!(Arc::ptr_eq(&cached.resolution, &left.resolution));
            // One resolve per session: the retries are deduplicated too.
            assert_eq!(fs::read_to_string(&counter).unwrap().lines().count(), 2);
        });
    }

    #[test]
    fn session_and_quality_changes_clear_stream_cache() {
        let client = YouTubeClient::new(Ql::Low);
        let sample = CachedStream {
            url: "https://example.com/cached?expire=9999999999&dur=90".to_string(),
            expires_at: now() + 3600,
            duration_secs: Some(90),
            download_cookie: None,
            resolution: Arc::new(()),
            headers: vec![("User-Agent".to_string(), "test".to_string())],
        };

        client.insert_stream_cache_for_test("yt:qtest", sample.clone());
        client.apply_session_settings(Some(Ql::High), None, None);
        assert_eq!(client.quality(), Ql::High);
        assert!(client.cached_stream("yt:qtest").is_none());

        client.insert_stream_cache_for_test("yt:stest", sample);
        client.apply_session(Some("SAPISID=abc".to_string()), Some("0".to_string()));
        assert!(client.cached_stream("yt:stest").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn invalidate_stream_during_inflight_resolve_does_not_populate_cache() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let counter = dir.join("count");
        install_fake_ytdlp(dir, 1, &counter);

        with_fake_ytdlp_path(dir, || {
            let client = Arc::new(YouTubeClient::new(Ql::Low));
            let track = test_track("yt:invalidateinflight");
            let leader = {
                let client = Arc::clone(&client);
                let track = track.clone();
                std::thread::spawn(move || client.stream(&track))
            };

            let deadline = Instant::now() + Duration::from_secs(5);
            while !counter.exists() {
                assert!(
                    !leader.is_finished() && Instant::now() < deadline,
                    "yt-dlp never started"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            client.invalidate_stream(&track.id);

            let resolved = leader.join().expect("leader thread");
            assert!(
                resolved.is_ok(),
                "expected leader resolve to finish cleanly before cache check: {resolved:?}"
            );
            assert!(
                client.cached_stream(&track.id).is_none(),
                "stale inflight resolve should not populate stream_cache after invalidate_stream"
            );
        });
    }
}
