use crate::appdata::{Action, AppConfig, AppPaths, Keybindings};
use crate::auth::{youtube_login_window, AuthSession};
use crate::core::track::{Acc, Track};
use crate::core::Core;
use crate::daemon::{send_request, RpcRequest};
use crate::downloads::{download_track, DownloadFormat};
use crate::lyrics::{LyricsClient, LyricsDoc};
use crate::playback::{CollectionKind, PlaybackCommand, PlaybackHandle, RepeatMode};
use crate::sources::soundcloud::{build_auth_link, Ql, ScState, SoundCloudClient};
use crossterm::event::{self, Event as CEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
    Frame, Terminal,
};
use std::cmp::min;
use std::collections::VecDeque;
use std::fs;
use std::io::{self, Write};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const REMOTE_PREFETCH_DEBOUNCE_MS: u64 = 75;

pub enum ScReq {
    Init,
    Home,
    Library,
    Browse(String, String, BrowseHint),
    ResolveCollection(String, String, CollectionKind, CollectionAction),
    Search(String),
    Suggest(String),
    Login,
    Logout,
    Art(String, String),
    Lyrics(Track),
    LikeTrack(Track),
    DownloadTracks(Vec<Track>),
    DownloadCollection(String, String),
}

enum ScEvt {
    State(ScState),
    View(String, ViewKind, Result<Vec<Track>, String>),
    Collection(
        String,
        CollectionKind,
        CollectionAction,
        Result<Vec<Track>, String>,
    ),
    Suggest(String, Result<Vec<String>, String>),
    Art(String, Result<Vec<u8>, String>),
    Lyrics(String, Result<Option<LyricsDoc>, String>),
    Notice(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BrowseHint {
    Artist,
    Playlist,
    Album,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewKind {
    Generic,
    Collection(CollectionKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CollectionAction {
    Play,
    Enqueue,
}

pub mod media;
use self::media::{wimg_command, Media};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Local,
    Sc,
}

struct ScSrv {
    tx: Sender<ScReq>,
    rx: Receiver<ScEvt>,
}

pub struct App {
    core: Core,
    pb: PlaybackHandle,
    sc: ScSrv,
    img: Media,
    md: Mode,
    lib_st: ListState,
    sc_st: ListState,
    res_st: ListState,
    q_st: ListState,
    dev_st: ListState,
    fld_st: ListState,
    devs: Vec<(String, bool)>,
    show_help: bool,
    help_scroll: u16,
    help_max_scroll: u16,
    show_dev: bool,
    show_fld: bool,
    show_lyrics: bool,
    show_viz: bool,
    keybindings: Keybindings,
    inp: bool,
    qry: String,
    sc_sugs: Vec<String>,
    sc_sug_st: ListState,
    sc_sug_due: Option<Instant>,
    sc_sug_last: String,
    lres: Vec<String>,
    lres_on: bool,
    sc_ids: Vec<String>,
    sc_title: String,
    sc_stack: Vec<(String, Vec<String>, ViewKind)>,
    sc_view_kind: ViewKind,
    sc_busy: bool,
    sc_info: ScState,
    fld: Option<usize>,
    msg: Option<(String, Instant)>,
    buffering_started: Option<Instant>,
    playback_error: Option<String>,
    show_buffering_status: bool,
    autoplay: bool,
    repeat_mode: RepeatMode,
    shuffle_on: bool,
    vol: f32,
    mute: bool,
    old_vol: f32,
    viz: Vec<f32>,
    art_box: Option<Rect>,
    logo_box: Option<Rect>,
    art_key: Option<String>,
    prefetch_due: Option<(String, Instant)>,
    lyrics_track_id: Option<String>,
    lyrics_doc: Option<LyricsDoc>,
    lyrics_loading: bool,
    lyrics_ready: bool,
}

impl App {
    fn new(
        core: Core,
        pb: PlaybackHandle,
        sc: ScSrv,
        show_buffering_status: bool,
        keybindings: Keybindings,
    ) -> Self {
        let mut lib_st = ListState::default();
        lib_st.select(Some(0));
        let mut sc_st = ListState::default();
        sc_st.select(Some(0));
        let mut res_st = ListState::default();
        res_st.select(Some(0));
        let mut sc_sug_st = ListState::default();
        sc_sug_st.select(Some(0));
        let mut q_st = ListState::default();
        q_st.select(Some(0));
        let mut dev_st = ListState::default();
        dev_st.select(Some(0));
        let mut fld_st = ListState::default();
        fld_st.select(Some(0));

        let has_warnings = !keybindings.warnings().is_empty();

        Self {
            md: if core.sc_on() { Mode::Sc } else { Mode::Local },
            core,
            pb,
            sc,
            img: Media::new(),
            lib_st,
            sc_st,
            res_st,
            q_st,
            dev_st,
            fld_st,
            devs: Vec::new(),
            show_help: has_warnings,
            help_scroll: 0,
            help_max_scroll: 0,
            show_dev: false,
            show_fld: false,
            show_lyrics: false,
            show_viz: false,
            keybindings,
            inp: false,
            qry: String::new(),
            sc_sugs: Vec::new(),
            sc_sug_st,
            sc_sug_due: None,
            sc_sug_last: String::new(),
            lres: Vec::new(),
            lres_on: false,
            sc_ids: Vec::new(),
            sc_title: "YouTube".to_string(),
            sc_stack: Vec::new(),
            sc_view_kind: ViewKind::Generic,
            sc_busy: false,
            sc_info: ScState::default(),
            fld: None,
            msg: None,
            buffering_started: None,
            playback_error: None,
            show_buffering_status,
            autoplay: false,
            repeat_mode: RepeatMode::Off,
            shuffle_on: false,
            vol: 1.0,
            mute: false,
            old_vol: 1.0,
            viz: vec![0.0; 32],
            art_box: None,
            logo_box: None,
            art_key: None,
            prefetch_due: None,
            lyrics_track_id: None,
            lyrics_doc: None,
            lyrics_loading: false,
            lyrics_ready: false,
        }
    }

    fn note(&mut self, msg: impl Into<String>) {
        self.msg = Some((msg.into(), Instant::now()));
    }

    fn playback_note(&mut self, msg: String) {
        if msg == "Buffering YouTube audio..." {
            self.buffering_started.get_or_insert_with(Instant::now);
            self.playback_error = None;
        } else if msg == "Playback started" {
            self.buffering_started = None;
            self.playback_error = None;
        } else if self.buffering_started.is_some() || is_playback_error(&msg) {
            self.buffering_started = None;
            self.playback_error = Some(msg.clone());
        }
        self.note(msg);
    }

    fn clean_msg(&mut self) {
        if self
            .msg
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(4))
        {
            self.msg = None;
        }
    }

    fn local_ids(&self) -> Vec<String> {
        self.core.ids_local()
    }

    fn list_ids(&self) -> Vec<String> {
        match self.md {
            Mode::Local => {
                if self.lres_on {
                    self.lres.clone()
                } else {
                    self.local_ids()
                }
            }
            Mode::Sc => self.sc_ids.clone(),
        }
    }

    fn pick_id(&self) -> Option<String> {
        match self.md {
            Mode::Local => {
                let ids = if self.lres_on {
                    &self.lres
                } else {
                    return self
                        .local_ids()
                        .get(self.lib_st.selected().unwrap_or(0))
                        .cloned();
                };
                ids.get(self.res_st.selected().unwrap_or(0)).cloned()
            }
            Mode::Sc => self.sc_ids.get(self.sc_st.selected().unwrap_or(0)).cloned(),
        }
    }

    fn collection_track_ids(&self) -> Option<Vec<String>> {
        let ViewKind::Collection(_) = self.sc_view_kind else {
            return None;
        };
        let ids = self
            .sc_ids
            .iter()
            .filter(|id| {
                self.core.track(id).is_some_and(|track| {
                    track.is_playable_remote() && track.acc != Some(Acc::Block)
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        (!ids.is_empty()).then_some(ids)
    }

    fn selected_collection_index(&self) -> Option<usize> {
        let ids = self.collection_track_ids()?;
        let selected_id = self.pick_id()?;
        ids.iter().position(|id| id == &selected_id)
    }

    fn play_collection_ids(&mut self, ids: Vec<String>, start_index: usize, kind: CollectionKind) {
        let _ = self.pb.tx.send(PlaybackCommand::PlayCollection {
            ids,
            start_index,
            kind,
        });
    }

    fn play_sel(&mut self) {
        if self.md == Mode::Sc {
            if let (Some(kind), Some(ids), Some(start_index)) = (
                match self.sc_view_kind {
                    ViewKind::Collection(kind) => Some(kind),
                    ViewKind::Generic => None,
                },
                self.collection_track_ids(),
                self.selected_collection_index(),
            ) {
                self.play_collection_ids(ids, start_index, kind);
                return;
            }
        }
        if let Some(id) = self.pick_id() {
            self.q_st.select(Some(0));
            let _ = self.pb.tx.send(PlaybackCommand::PlayNow(id));
        }
    }

    fn activate_sel(&mut self) {
        if self.md == Mode::Sc {
            if let Some(track) = self.pick_track() {
                if track.is_remote_browse() {
                    self.open_browse_track(&track);
                    return;
                }
            }
        }
        self.play_sel();
    }

    fn add_q(&mut self) {
        if let Some(track) = self.pick_track() {
            if track.is_remote_browse() {
                self.note(format!(
                    "use {} to play or {} to queue this playlist or album",
                    self.keybindings.primary_label(Action::PlayCollection),
                    self.keybindings.primary_label(Action::QueueCollection),
                ));
                return;
            }
            let id = track.id;
            let _ = self.pb.tx.send(PlaybackCommand::Enqueue(id));
            self.note("queued");
        }
    }

    fn play_collection_action(&mut self) {
        if let Some(track) = self.pick_track() {
            if track.is_remote_browse() {
                if let Some(kind) = collection_kind_from_browse(&track) {
                    self.sc_busy = true;
                    let _ = self.sc.tx.send(ScReq::ResolveCollection(
                        track.browse_id().unwrap_or_default().to_string(),
                        track.title.clone(),
                        kind,
                        CollectionAction::Play,
                    ));
                } else {
                    self.note("open the artist page first");
                }
                return;
            }
        }

        let Some(kind) = self.current_collection_kind() else {
            self.note("open a playlist or album first");
            return;
        };
        let Some(ids) = self.collection_track_ids() else {
            self.note("no playable tracks were found in this collection");
            return;
        };
        self.play_collection_ids(ids, 0, kind);
    }

    fn queue_collection_action(&mut self) {
        if let Some(track) = self.pick_track() {
            if track.is_remote_browse() {
                if let Some(kind) = collection_kind_from_browse(&track) {
                    self.sc_busy = true;
                    let _ = self.sc.tx.send(ScReq::ResolveCollection(
                        track.browse_id().unwrap_or_default().to_string(),
                        track.title.clone(),
                        kind,
                        CollectionAction::Enqueue,
                    ));
                } else {
                    self.note("artists can be opened, but not queued as a collection");
                }
                return;
            }
        }

        let Some(ids) = self.collection_track_ids() else {
            self.note("open a playlist or album first");
            return;
        };
        let _ = self.pb.tx.send(PlaybackCommand::EnqueueMany(ids));
        self.note("collection queued");
    }

    fn clear_queue(&mut self) {
        let _ = self.pb.tx.send(PlaybackCommand::ClearQueue);
        self.q_st.select(Some(0));
        self.note("queue cleared");
    }

    fn pick_track(&self) -> Option<Track> {
        self.pick_id().and_then(|id| self.core.track(&id))
    }

    fn cur_track(&self) -> Option<Track> {
        self.core.cur_id().and_then(|id| self.core.track(&id))
    }

    fn like_candidate_track(&self) -> Option<Track> {
        self.cur_track()
            .filter(|track| track.is_playable_remote() && track.acc != Some(Acc::Block))
            .or_else(|| {
                self.pick_track()
                    .filter(|track| track.is_playable_remote() && track.acc != Some(Acc::Block))
            })
    }

    fn like_selected_track(&mut self) {
        let Some(track) = self.like_candidate_track() else {
            self.note("select or play a YouTube track first");
            return;
        };
        self.sc_busy = true;
        self.note("saving to YouTube Music");
        let _ = self.sc.tx.send(ScReq::LikeTrack(track));
    }

    fn download_selected(&mut self) {
        let Some(track) = self.pick_track().or_else(|| self.cur_track()) else {
            self.note("select a track or collection to download");
            return;
        };

        if track.is_remote_browse() {
            if track.is_artist_browse() {
                self.note("artist pages cannot be downloaded as a collection");
                return;
            }
            let Some(browse_id) = track.browse_id() else {
                self.note("this collection cannot be downloaded");
                return;
            };
            self.sc_busy = true;
            self.note(format!("downloading {}", track.title));
            let _ = self.sc.tx.send(ScReq::DownloadCollection(
                browse_id.to_string(),
                track.title.clone(),
            ));
            return;
        }

        self.sc_busy = true;
        self.note(format!("downloading {}", track.title));
        let _ = self.sc.tx.send(ScReq::DownloadTracks(vec![track]));
    }

    fn next_item(&mut self) {
        let len = self.list_ids().len();
        if len == 0 {
            return;
        }
        let st = match self.md {
            Mode::Local if self.lres_on => &mut self.res_st,
            Mode::Local => &mut self.lib_st,
            Mode::Sc => &mut self.sc_st,
        };
        let i = st.selected().unwrap_or(0);
        st.select(Some((i + 1) % len));
        self.img.mark();
    }

    fn prev_item(&mut self) {
        let len = self.list_ids().len();
        if len == 0 {
            return;
        }
        let st = match self.md {
            Mode::Local if self.lres_on => &mut self.res_st,
            Mode::Local => &mut self.lib_st,
            Mode::Sc => &mut self.sc_st,
        };
        let i = st.selected().unwrap_or(0);
        st.select(Some(if i == 0 { len.saturating_sub(1) } else { i - 1 }));
        self.img.mark();
    }

    fn next_suggestion(&mut self) {
        let len = self.sc_sugs.len();
        if len == 0 {
            return;
        }
        let i = self.sc_sug_st.selected().unwrap_or(0);
        self.sc_sug_st.select(Some((i + 1) % len));
    }

    fn prev_suggestion(&mut self) {
        let len = self.sc_sugs.len();
        if len == 0 {
            return;
        }
        let i = self.sc_sug_st.selected().unwrap_or(0);
        self.sc_sug_st
            .select(Some(if i == 0 { len.saturating_sub(1) } else { i - 1 }));
    }

    fn selected_suggestion(&self) -> Option<String> {
        self.sc_sug_st
            .selected()
            .and_then(|i| self.sc_sugs.get(i))
            .cloned()
    }

    fn clear_suggestions(&mut self) {
        self.sc_sugs.clear();
        self.sc_sug_st.select(Some(0));
        self.sc_sug_due = None;
        self.sc_sug_last.clear();
    }

    fn schedule_suggestions(&mut self) {
        if self.md != Mode::Sc {
            return;
        }
        let trimmed = self.qry.trim();
        if trimmed.len() < 2 {
            self.clear_suggestions();
            return;
        }
        self.sc_sug_due = Some(Instant::now() + Duration::from_millis(140));
    }

    fn poll_suggestions(&mut self) {
        if self.md != Mode::Sc || !self.inp {
            return;
        }
        let Some(due) = self.sc_sug_due else {
            return;
        };
        if Instant::now() < due {
            return;
        }
        let query = self.qry.trim().to_string();
        self.sc_sug_due = None;
        if query.len() < 2 || query == self.sc_sug_last {
            return;
        }
        self.sc_sug_last = query.clone();
        let _ = self.sc.tx.send(ScReq::Suggest(query));
    }

    fn accept_suggestion(&mut self) {
        if let Some(suggestion) = self.selected_suggestion() {
            self.qry = suggestion;
            self.schedule_suggestions();
        }
    }

    fn next_q(&mut self) {
        let len = self.core.q_ids().len();
        if len == 0 {
            return;
        }
        let i = self.q_st.selected().unwrap_or(0);
        self.q_st.select(Some((i + 1) % len));
    }

    fn prev_q(&mut self) {
        let len = self.core.q_ids().len();
        if len == 0 {
            return;
        }
        let i = self.q_st.selected().unwrap_or(0);
        self.q_st
            .select(Some(if i == 0 { len.saturating_sub(1) } else { i - 1 }));
    }

    fn next_dev(&mut self) {
        let len = self.devs.len();
        if len == 0 {
            return;
        }
        let i = self.dev_st.selected().unwrap_or(0);
        self.dev_st.select(Some((i + 1) % len));
    }

    fn prev_dev(&mut self) {
        let len = self.devs.len();
        if len == 0 {
            return;
        }
        let i = self.dev_st.selected().unwrap_or(0);
        self.dev_st
            .select(Some(if i == 0 { len.saturating_sub(1) } else { i - 1 }));
    }

    fn next_fld(&mut self) {
        let len = self.core.scan_paths.lock().unwrap().len();
        if len == 0 {
            return;
        }
        let i = self.fld_st.selected().unwrap_or(0);
        self.fld_st.select(Some((i + 1) % len));
    }

    fn prev_fld(&mut self) {
        let len = self.core.scan_paths.lock().unwrap().len();
        if len == 0 {
            return;
        }
        let i = self.fld_st.selected().unwrap_or(0);
        self.fld_st
            .select(Some(if i == 0 { len.saturating_sub(1) } else { i - 1 }));
    }

    fn toggle_mode(&mut self) {
        self.md = if self.md == Mode::Local {
            Mode::Sc
        } else {
            Mode::Local
        };
        self.inp = false;
        self.show_fld = false;
        self.show_lyrics = false;
        self.lres_on = false;
        self.qry.clear();
        self.clear_suggestions();
        self.img.mark();
        if self.md == Mode::Sc && self.sc_ids.is_empty() && !self.sc_busy {
            self.load_home(false);
        }
    }

    fn search(&mut self) {
        let q = self.qry.trim().to_string();
        if q.is_empty() {
            self.inp = false;
            self.clear_suggestions();
            return;
        }
        match self.md {
            Mode::Local => {
                let fld = self
                    .fld
                    .and_then(|i| self.core.scan_paths.lock().unwrap().get(i).cloned());
                let ql = q.to_ascii_lowercase();
                let ids = self
                    .local_ids()
                    .into_iter()
                    .filter(|id| {
                        self.core.track(id).is_some_and(|tr| {
                            let name = tr.title.to_ascii_lowercase();
                            let who = tr.who().to_ascii_lowercase();
                            let ok = name.contains(&ql) || who.contains(&ql);
                            let in_fld = if let Some(fld) = fld.as_ref() {
                                tr.path.as_ref().is_some_and(|p| p.starts_with(fld))
                            } else {
                                true
                            };
                            ok && in_fld
                        })
                    })
                    .collect::<Vec<_>>();
                self.lres = ids;
                self.lres_on = true;
                self.res_st.select(Some(0));
                self.inp = false;
                self.note(format!("{} match(es)", self.lres.len()));
            }
            Mode::Sc => {
                self.push_sc_view();
                self.sc_busy = true;
                let _ = self.sc.tx.send(ScReq::Search(q.clone()));
                self.inp = false;
                self.sc_sug_last = q;
                self.clear_suggestions();
            }
        }
    }

    fn selected_sc_track(&self) -> Option<Track> {
        (self.md == Mode::Sc)
            .then(|| self.pick_track())
            .flatten()
            .filter(|tr| tr.is_sc())
    }

    fn sel_art(&self) -> Option<Track> {
        if self.md == Mode::Sc {
            if let Some(track) = self.pick_track().filter(|tr| tr.is_sc()) {
                return Some(track);
            }
        }

        self.cur_track().filter(|tr| tr.is_sc())
    }

    fn overlay_active(&self) -> bool {
        self.show_help || self.show_dev || self.show_fld || self.show_lyrics || self.inp
    }

    fn sync_art(&mut self) {
        let art = self.sel_art();
        let next = art.as_ref().map(|tr| tr.id.clone());
        if self.art_key != next {
            self.img.mark();
            self.art_key = next;
            self.prefetch_due = art.as_ref().and_then(|track| {
                (track.is_playable_remote() && track.acc != Some(Acc::Block)).then(|| {
                    (
                        track.id.clone(),
                        Instant::now() + Duration::from_millis(REMOTE_PREFETCH_DEBOUNCE_MS),
                    )
                })
            });
        }
        if let Some(tr) = art {
            if let Some(url) = tr.art.clone() {
                self.img.want(&tr.id, &url, &self.sc.tx);
            }
        }
    }

    fn poll_prefetch(&mut self) {
        let Some((track_id, due)) = self.prefetch_due.clone() else {
            return;
        };
        if Instant::now() < due {
            return;
        }
        self.prefetch_due = None;
        let _ = self.pb.tx.send(PlaybackCommand::PrefetchTrack(track_id));
    }

    fn sync_lyrics(&mut self) {
        let current = self.cur_track();
        let next_id = current.as_ref().map(|track| track.id.clone());
        if next_id == self.lyrics_track_id {
            return;
        }

        self.lyrics_track_id = next_id;
        self.lyrics_doc = None;
        self.lyrics_loading = false;
        self.lyrics_ready = false;

        if let Some(track) = current {
            self.lyrics_loading = true;
            let _ = self.sc.tx.send(ScReq::Lyrics(track));
        }
    }

    fn preview_art(&mut self) -> anyhow::Result<()> {
        let Some(key) = self.art_key.as_deref() else {
            anyhow::bail!("No artwork is selected yet");
        };
        let bytes = self
            .img
            .art_bytes(key)
            .ok_or_else(|| anyhow::anyhow!("Artwork is not downloaded yet"))?;
        preview_bytes_with_wimg(&bytes)
    }

    fn set_sc_view(&mut self, title: impl Into<String>, tracks: Vec<Track>) {
        let ids = tracks
            .iter()
            .map(|track| track.id.clone())
            .collect::<Vec<_>>();
        let first_prefetch = tracks
            .first()
            .filter(|track| track.is_playable_remote() && track.acc != Some(Acc::Block))
            .map(|track| track.id.clone());
        self.core.put_tracks(tracks);
        self.sc_title = title.into();
        self.sc_ids = ids;
        self.sc_st.select(Some(0));
        self.img.mark();
        if let Some(track_id) = first_prefetch {
            let _ = self.pb.tx.send(PlaybackCommand::PrefetchTrack(track_id));
        }
    }

    fn current_collection_kind(&self) -> Option<CollectionKind> {
        match self.sc_view_kind {
            ViewKind::Collection(kind) => Some(kind),
            ViewKind::Generic => None,
        }
    }

    fn push_sc_view(&mut self) {
        if !self.sc_ids.is_empty() {
            self.sc_stack.push((
                self.sc_title.clone(),
                self.sc_ids.clone(),
                self.sc_view_kind,
            ));
        }
    }

    fn pop_sc_view(&mut self) {
        if let Some((title, ids, view_kind)) = self.sc_stack.pop() {
            self.sc_title = title;
            self.sc_ids = ids;
            self.sc_view_kind = view_kind;
            self.sc_st.select(Some(0));
            self.img.mark();
        }
    }

    fn load_home(&mut self, push_stack: bool) {
        if push_stack {
            self.push_sc_view();
        } else {
            self.sc_stack.clear();
        }
        self.sc_busy = true;
        let _ = self.sc.tx.send(ScReq::Home);
    }

    fn load_library(&mut self, push_stack: bool) {
        if push_stack {
            self.push_sc_view();
        } else {
            self.sc_stack.clear();
        }
        self.sc_busy = true;
        let _ = self.sc.tx.send(ScReq::Library);
    }

    fn open_browse_track(&mut self, track: &Track) {
        let Some(browse_id) = track.browse_id() else {
            return;
        };
        self.push_sc_view();
        self.sc_busy = true;
        let _ = self.sc.tx.send(ScReq::Browse(
            browse_id.to_string(),
            track.title.clone(),
            browse_hint_from_track(track),
        ));
    }

    fn dispatch_normal_action(
        &mut self,
        action: Action,
        cfg: &Arc<Mutex<AppConfig>>,
        paths: &AppPaths,
    ) -> NormalActionOutcome {
        match action {
            Action::Quit => return NormalActionOutcome::Quit,
            Action::MinimizeToTray => return NormalActionOutcome::MinimizeToTray,
            Action::PreviewArt => return NormalActionOutcome::PreviewArt,
            Action::SwitchMode => self.toggle_mode(),
            Action::Help => {
                self.show_help = true;
                self.help_scroll = 0;
                self.img.mark();
            }
            Action::AudioDevices => {
                self.show_dev = true;
                let _ = self.pb.tx.send(PlaybackCommand::ListDevices);
                self.img.mark();
            }
            Action::LocalFolders => {
                if self.md == Mode::Local {
                    self.show_fld = true;
                    self.img.mark();
                }
            }
            Action::Search => {
                if self.md == Mode::Local && !self.core.scan_paths.lock().unwrap().is_empty() {
                    self.show_fld = true;
                    self.img.mark();
                } else {
                    self.inp = true;
                    self.qry.clear();
                    self.clear_suggestions();
                    self.img.mark();
                }
            }
            Action::YoutubeLogin => {
                if self.md == Mode::Sc {
                    self.note("opening the YouTube login window");
                    self.sc_busy = true;
                    let _ = self.sc.tx.send(ScReq::Login);
                }
            }
            Action::YoutubeLogout => {
                if self.md == Mode::Sc && self.sc_info.user {
                    self.note("signing out of YouTube");
                    self.sc_busy = true;
                    let _ = self.sc.tx.send(ScReq::Logout);
                }
            }
            Action::YoutubeHome => {
                if self.md == Mode::Sc {
                    self.load_home(false);
                }
            }
            Action::AccountPlaylists => {
                if self.md == Mode::Sc {
                    self.load_library(false);
                }
            }
            Action::GoBack => {
                if self.md == Mode::Sc {
                    self.pop_sc_view();
                }
            }
            Action::OpenLink => {
                if let Some(tr) = self.selected_sc_track() {
                    if let Some(link) = tr.link {
                        let _ = webbrowser::open(&build_auth_link(&link));
                        self.note("opened in browser");
                    }
                } else if self.md == Mode::Sc {
                    self.note("select a YouTube item first");
                }
            }
            Action::Lyrics => {
                self.show_lyrics = !self.show_lyrics;
                self.img.mark();
            }
            Action::Download => self.download_selected(),
            Action::TogglePause => {
                let _ = self.pb.tx.send(PlaybackCommand::TogglePause);
            }
            Action::Resume => {
                let _ = self.pb.tx.send(PlaybackCommand::Resume);
            }
            Action::NextTrack => {
                let _ = self.pb.tx.send(PlaybackCommand::Next);
            }
            Action::PrevTrack => {
                let _ = self.pb.tx.send(PlaybackCommand::Prev);
            }
            Action::Visualizer => {
                self.show_viz = !self.show_viz;
                let _ = self.pb.tx.send(PlaybackCommand::ToggleVisualizer);
            }
            Action::ToggleBufferingStatus => {
                self.show_buffering_status = !self.show_buffering_status;
                let saved = {
                    let mut current = cfg.lock().unwrap();
                    current.show_buffering_status = self.show_buffering_status;
                    current.save(paths).map_err(|err| err.to_string())
                };
                match saved {
                    Ok(()) => self.note(format!(
                        "buffering status {}",
                        if self.show_buffering_status {
                            "on"
                        } else {
                            "off"
                        }
                    )),
                    Err(err) => self.note(err),
                }
            }
            Action::ToggleAutoplay => {
                let _ = self.pb.tx.send(PlaybackCommand::ToggleAutoplay);
            }
            Action::CycleRepeat => {
                let _ = self.pb.tx.send(PlaybackCommand::ToggleRepeat);
            }
            Action::ToggleShuffle => {
                let _ = self.pb.tx.send(PlaybackCommand::ToggleShuffle);
            }
            Action::AddToQueue => self.add_q(),
            Action::LikeTrack => self.like_selected_track(),
            Action::ClearQueue => self.clear_queue(),
            Action::PlayCollection => self.play_collection_action(),
            Action::QueueCollection => self.queue_collection_action(),
            Action::PlayOrOpen => self.activate_sel(),
            Action::MoveDown => self.next_item(),
            Action::MoveUp => self.prev_item(),
            Action::QueueDown => self.next_q(),
            Action::QueueUp => self.prev_q(),
            Action::VolumeUp => {
                let _ = self.pb.tx.send(PlaybackCommand::VolumeUp);
                self.note("volume up");
            }
            Action::VolumeDown => {
                let _ = self.pb.tx.send(PlaybackCommand::VolumeDown);
                self.note("volume down");
            }
            Action::Mute => {
                let _ = self.pb.tx.send(PlaybackCommand::ToggleMute);
                if self.mute {
                    self.mute = false;
                    self.vol = self.old_vol;
                    self.note("unmuted");
                } else {
                    self.old_vol = self.vol;
                    self.mute = true;
                    self.note("muted");
                }
            }
            Action::SeekForward5 => {
                let _ = self.pb.tx.send(PlaybackCommand::SkipForward(5));
                self.note("+5s");
            }
            Action::SeekBackward5 => {
                let _ = self.pb.tx.send(PlaybackCommand::SkipBackward(5));
                self.note("-5s");
            }
            Action::SeekForward30 => {
                let _ = self.pb.tx.send(PlaybackCommand::SkipForward(30));
                self.note("+30s");
            }
            Action::SeekBackward30 => {
                let _ = self.pb.tx.send(PlaybackCommand::SkipBackward(30));
                self.note("-30s");
            }
        }
        NormalActionOutcome::Handled
    }

    fn dispatch_normal_key(
        &mut self,
        key: &KeyEvent,
        cfg: &Arc<Mutex<AppConfig>>,
        paths: &AppPaths,
    ) -> NormalActionOutcome {
        let Some(action) = self.keybindings.action_for_key(key) else {
            return NormalActionOutcome::Handled;
        };
        self.dispatch_normal_action(action, cfg, paths)
    }

    #[cfg(test)]
    fn handle_help_key(&mut self, key: &KeyEvent) {
        let _ = self.dispatch_help_key(key);
    }

    fn dispatch_help_key(&mut self, key: &KeyEvent) -> NormalActionOutcome {
        let action = self.keybindings.action_for_key(key);
        if key.code == KeyCode::Esc || matches!(action, Some(Action::Quit | Action::Help)) {
            self.show_help = false;
            self.help_scroll = 0;
            self.img.mark();
        } else if key.code == KeyCode::Down || action == Some(Action::MoveDown) {
            self.help_scroll = self.help_scroll.saturating_add(1).min(self.help_max_scroll);
        } else if key.code == KeyCode::Up || action == Some(Action::MoveUp) {
            self.help_scroll = self.help_scroll.saturating_sub(1);
        } else if key.code == KeyCode::PageDown {
            self.help_scroll = self.help_scroll.saturating_add(6).min(self.help_max_scroll);
        } else if key.code == KeyCode::PageUp {
            self.help_scroll = self.help_scroll.saturating_sub(6);
        } else if action == Some(Action::MinimizeToTray) {
            return NormalActionOutcome::MinimizeToTray;
        }
        NormalActionOutcome::Handled
    }

    fn dispatch_devices_key(&mut self, key: &KeyEvent) -> NormalActionOutcome {
        let action = self.keybindings.action_for_key(key);
        if key.code == KeyCode::Esc || action == Some(Action::AudioDevices) {
            self.show_dev = false;
            self.img.mark();
        } else if action == Some(Action::Quit) {
            return NormalActionOutcome::Quit;
        } else if key.code == KeyCode::Down || action == Some(Action::MoveDown) {
            self.next_dev();
        } else if key.code == KeyCode::Up || action == Some(Action::MoveUp) {
            self.prev_dev();
        } else if key.code == KeyCode::Enter {
            if let Some(i) = self.dev_st.selected() {
                if let Some((name, _)) = self.devs.get(i) {
                    let _ = self.pb.tx.send(PlaybackCommand::SwitchDevice(name.clone()));
                    self.note(format!("device {}", name));
                }
            }
            self.show_dev = false;
            self.img.mark();
        } else if action == Some(Action::MinimizeToTray) {
            return NormalActionOutcome::MinimizeToTray;
        }
        NormalActionOutcome::Handled
    }

    #[cfg(test)]
    fn handle_folders_key(&mut self, key: &KeyEvent) -> bool {
        matches!(self.dispatch_folders_key(key), NormalActionOutcome::Quit)
    }

    fn dispatch_folders_key(&mut self, key: &KeyEvent) -> NormalActionOutcome {
        let action = self.keybindings.action_for_key(key);
        if key.code == KeyCode::Esc {
            self.show_fld = false;
            self.img.mark();
        } else if key.modifiers == KeyModifiers::NONE && key.code == KeyCode::Char('d') {
            if let Some(i) = self.fld_st.selected() {
                let _ = self.core.remove_scan_path(i);
            }
        } else if key.modifiers == KeyModifiers::NONE && key.code == KeyCode::Char('a') {
            self.fld = None;
            self.show_fld = false;
            self.inp = true;
            self.img.mark();
        } else if key.code == KeyCode::Enter {
            let ps = self.core.scan_paths.lock().unwrap();
            self.fld = if ps.is_empty() {
                None
            } else {
                self.fld_st.selected()
            };
            drop(ps);
            self.show_fld = false;
            self.inp = true;
            self.img.mark();
        } else if action == Some(Action::LocalFolders) {
            self.show_fld = false;
            self.img.mark();
        } else if action == Some(Action::Quit) {
            return NormalActionOutcome::Quit;
        } else if key.code == KeyCode::Down || action == Some(Action::MoveDown) {
            self.next_fld();
        } else if key.code == KeyCode::Up || action == Some(Action::MoveUp) {
            self.prev_fld();
        } else if action == Some(Action::MinimizeToTray) {
            return NormalActionOutcome::MinimizeToTray;
        }
        NormalActionOutcome::Handled
    }

    fn dispatch_lyrics_key(&mut self, key: &KeyEvent) -> NormalActionOutcome {
        let action = self.keybindings.action_for_key(key);
        if key.code == KeyCode::Esc || action == Some(Action::Lyrics) {
            self.show_lyrics = false;
            self.img.mark();
        } else if action == Some(Action::Quit) {
            return NormalActionOutcome::Quit;
        } else if action == Some(Action::MinimizeToTray) {
            return NormalActionOutcome::MinimizeToTray;
        }
        NormalActionOutcome::Handled
    }

    fn dispatch_input_key(&mut self, key: &KeyEvent) -> NormalActionOutcome {
        match key.code {
            KeyCode::Esc => {
                self.inp = false;
                self.qry.clear();
                self.clear_suggestions();
                self.img.mark();
            }
            KeyCode::Enter => self.search(),
            KeyCode::Tab | KeyCode::Right if self.md == Mode::Sc => {
                self.accept_suggestion();
            }
            KeyCode::Down if self.md == Mode::Sc => self.next_suggestion(),
            KeyCode::Up if self.md == Mode::Sc => self.prev_suggestion(),
            KeyCode::Backspace => {
                self.qry.pop();
                self.schedule_suggestions();
            }
            KeyCode::Char(c) => {
                self.qry.push(c);
                self.schedule_suggestions();
            }
            _ => {}
        }
        NormalActionOutcome::Handled
    }

    fn dispatch_key_press(
        &mut self,
        key: &KeyEvent,
        cfg: &Arc<Mutex<AppConfig>>,
        paths: &AppPaths,
    ) -> NormalActionOutcome {
        if self.show_help {
            return self.dispatch_help_key(key);
        }
        if self.show_dev {
            return self.dispatch_devices_key(key);
        }
        if self.show_fld {
            return self.dispatch_folders_key(key);
        }
        if self.show_lyrics {
            return self.dispatch_lyrics_key(key);
        }
        if self.inp {
            return self.dispatch_input_key(key);
        }
        self.dispatch_normal_key(key, cfg, paths)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NormalActionOutcome {
    Handled,
    Quit,
    MinimizeToTray,
    PreviewArt,
}

fn browse_hint_from_track(track: &Track) -> BrowseHint {
    if track.is_artist_browse() {
        BrowseHint::Artist
    } else if track.is_album_browse() {
        BrowseHint::Album
    } else {
        BrowseHint::Playlist
    }
}

fn collection_kind_from_browse(track: &Track) -> Option<CollectionKind> {
    match browse_hint_from_track(track) {
        BrowseHint::Artist => None,
        BrowseHint::Playlist => Some(CollectionKind::Playlist),
        BrowseHint::Album => Some(CollectionKind::Album),
    }
}

fn view_kind_from_browse_hint(hint: BrowseHint) -> ViewKind {
    match hint {
        BrowseHint::Playlist => ViewKind::Collection(CollectionKind::Playlist),
        BrowseHint::Album => ViewKind::Collection(CollectionKind::Album),
        BrowseHint::Artist => ViewKind::Generic,
    }
}

pub fn run_ui(
    core: Core,
    pb: PlaybackHandle,
    sc_cli: Arc<Mutex<SoundCloudClient>>,
    playback_sc_cli: Arc<Mutex<SoundCloudClient>>,
    paths: AppPaths,
    cfg: Arc<Mutex<AppConfig>>,
) -> anyhow::Result<()> {
    let out = io::stdout();
    crossterm::terminal::enable_raw_mode()?;
    let backend = CrosstermBackend::new(out);
    let mut term = Terminal::new(backend)?;
    term.clear()?;

    let (tx, rx): (Sender<CEvent>, Receiver<CEvent>) = mpsc::channel();
    let input_paused = Arc::new(AtomicBool::new(false));
    let input_paused_bg = input_paused.clone();
    thread::spawn(move || loop {
        if input_paused_bg.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        if event::poll(Duration::from_millis(50)).unwrap_or(false) {
            if let Ok(ev) = event::read() {
                if tx.send(ev).is_err() {
                    break;
                }
            }
        }
    });

    let sc = start_sc(sc_cli, playback_sc_cli, paths.clone(), cfg.clone());
    let (show_buffering_status, keybindings) = {
        let current = cfg.lock().unwrap();
        (current.show_buffering_status, current.keybindings.clone())
    };
    let mut app = App::new(core, pb, sc, show_buffering_status, keybindings);
    let _ = app.sc.tx.send(ScReq::Init);
    let _ = app.pb.tx.send(PlaybackCommand::ListDevices);
    let mut overlay_was_active = false;

    let clear_screen_on_exit = 'ui: loop {
        app.clean_msg();
        while let Ok(list) = app.pb.devices_rx.try_recv() {
            app.devs = list;
        }
        while let Ok(autoplay) = app.pb.autoplay_rx.try_recv() {
            app.autoplay = autoplay;
        }
        while let Ok(repeat_mode) = app.pb.repeat_rx.try_recv() {
            app.repeat_mode = repeat_mode;
        }
        while let Ok(shuffle_on) = app.pb.shuffle_rx.try_recv() {
            app.shuffle_on = shuffle_on;
        }
        while let Ok(vol) = app.pb.volume_rx.try_recv() {
            app.vol = vol;
        }
        while let Ok(v) = app.pb.visualizer_rx.try_recv() {
            app.viz = v;
        }
        while let Ok(msg) = app.pb.msg_rx.try_recv() {
            app.playback_note(msg);
        }
        while let Ok(ev) = app.sc.rx.try_recv() {
            match ev {
                ScEvt::State(st) => {
                    app.sc_busy = false;
                    if let Some(msg) = st.msg.clone() {
                        app.note(msg);
                    }
                    app.sc_info = st;
                }
                ScEvt::View(title, view_kind, res) => {
                    app.sc_busy = false;
                    match res {
                        Ok(list) => {
                            let count = list.len();
                            app.set_sc_view(title, list);
                            app.sc_view_kind = view_kind;
                            app.note(format!("{} YouTube item(s)", count));
                        }
                        Err(e) => {
                            app.sc_view_kind = ViewKind::Generic;
                            app.note(e);
                        }
                    }
                }
                ScEvt::Collection(title, kind, action, res) => {
                    app.sc_busy = false;
                    match res {
                        Ok(list) => {
                            let ids = list
                                .iter()
                                .filter(|track| {
                                    track.is_playable_remote() && track.acc != Some(Acc::Block)
                                })
                                .map(|track| track.id.clone())
                                .collect::<Vec<_>>();
                            app.core.put_tracks(list.clone());

                            if ids.is_empty() {
                                app.note("no playable tracks were found in that collection");
                                continue;
                            }

                            match action {
                                CollectionAction::Play => {
                                    app.set_sc_view(title, list);
                                    app.sc_view_kind = ViewKind::Collection(kind);
                                    app.play_collection_ids(ids, 0, kind);
                                    app.note("collection started");
                                }
                                CollectionAction::Enqueue => {
                                    let _ = app.pb.tx.send(PlaybackCommand::EnqueueMany(ids));
                                    app.note("collection queued");
                                }
                            }
                        }
                        Err(e) => app.note(e),
                    }
                }
                ScEvt::Suggest(query, res) => {
                    if app.inp && query == app.qry.trim() {
                        match res {
                            Ok(list) => {
                                app.sc_sugs = list;
                                app.sc_sug_st.select(Some(0));
                            }
                            Err(_) => app.clear_suggestions(),
                        }
                    }
                }
                ScEvt::Art(key, dat) => {
                    app.img.put(key, dat);
                }
                ScEvt::Lyrics(track_id, res) => {
                    if app.lyrics_track_id.as_deref() == Some(track_id.as_str()) {
                        app.lyrics_loading = false;
                        app.lyrics_ready = true;
                        app.lyrics_doc = res.ok().flatten();
                    }
                }
                ScEvt::Notice(msg) => {
                    app.sc_busy = false;
                    app.note(msg);
                }
            }
        }

        app.poll_suggestions();
        app.poll_prefetch();
        app.sync_art();
        app.sync_lyrics();
        let overlay_active = app.overlay_active();
        if overlay_active != overlay_was_active {
            term.clear()?;
            app.img.mark();
            overlay_was_active = overlay_active;
        }
        term.draw(|f| draw_ui(f, &mut app))?;

        let hide_img = overlay_active;
        let cov = match (app.art_box, app.art_key.as_deref()) {
            (Some(rect), Some(key)) => Some((key, rect)),
            (Some(rect), None) => Some(("", rect)),
            _ => None,
        };
        app.img.draw(cov, app.logo_box, false, hide_img)?;

        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(50)) {
            match ev {
                CEvent::Key(key) if key.kind == KeyEventKind::Press => {
                    match app.dispatch_key_press(&key, &cfg, &paths) {
                        NormalActionOutcome::Handled => {}
                        NormalActionOutcome::Quit => match shutdown_daemon_from_cfg(&cfg) {
                            Ok(()) => break 'ui true,
                            Err(err) => app.note(err),
                        },
                        NormalActionOutcome::MinimizeToTray => {
                            match crate::tray::spawn_tray_process() {
                                Ok(()) => break 'ui true,
                                Err(err) => app.note(format!("tray error: {err}")),
                            }
                        }
                        NormalActionOutcome::PreviewArt => {
                            input_paused.store(true, Ordering::Relaxed);
                            thread::sleep(Duration::from_millis(70));
                            let res = app.preview_art();
                            let _ = term.clear();
                            let _ = term.hide_cursor();
                            input_paused.store(false, Ordering::Relaxed);
                            match res {
                                Ok(()) => app.note("art preview closed"),
                                Err(err) => app.note(err.to_string()),
                            }
                            app.img.mark();
                        }
                    }
                }
                _ => {}
            }
        }
    };

    crossterm::terminal::disable_raw_mode()?;
    term.show_cursor()?;
    drop(term);
    if clear_screen_on_exit {
        clear_terminal_screen()?;
    }
    Ok(())
}

fn clear_terminal_screen() -> io::Result<()> {
    let mut out = io::stdout();
    crossterm::execute!(
        out,
        crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
        crossterm::cursor::MoveTo(0, 0)
    )
}

fn shutdown_daemon_from_cfg(cfg: &Arc<Mutex<AppConfig>>) -> Result<(), String> {
    let addr = cfg.lock().unwrap().daemon_addr.clone();
    crate::daemon::shutdown_and_wait(&addr, Duration::from_secs(3)).map_err(|err| err.to_string())
}

fn apply_auth_session(
    clients: &[Arc<Mutex<SoundCloudClient>>],
    cfg: &Arc<Mutex<AppConfig>>,
    paths: &AppPaths,
    session: AuthSession,
) -> Result<ScState, String> {
    let mut verified = clients
        .first()
        .ok_or_else(|| "No YouTube client is available".to_string())?
        .lock()
        .unwrap()
        .clone();
    verified.set_cookie_header(Some(session.cookie_header.clone()));
    verified.set_auth_user(session.auth_user.clone());
    let state = verified.login().map_err(|err| err.to_string())?;

    {
        let mut cfg = cfg.lock().unwrap();
        cfg.youtube_cookie_header = Some(session.cookie_header);
        cfg.youtube_cookie_file = None;
        cfg.youtube_auth_user = session.auth_user;
        cfg.save(paths).map_err(|err| err.to_string())?;
    }

    for client in clients {
        *client.lock().unwrap() = verified.clone();
    }
    reload_daemon_auth(cfg)?;
    Ok(state)
}

fn clear_auth_session(
    clients: &[Arc<Mutex<SoundCloudClient>>],
    cfg: &Arc<Mutex<AppConfig>>,
    paths: &AppPaths,
) -> Result<ScState, String> {
    {
        let mut cfg = cfg.lock().unwrap();
        cfg.youtube_cookie_header = None;
        cfg.youtube_cookie_file = None;
        cfg.youtube_auth_user = None;
        cfg.save(paths).map_err(|err| err.to_string())?;
    }

    let first = clients
        .first()
        .ok_or_else(|| "No YouTube client is available".to_string())?;
    let state = first
        .lock()
        .unwrap()
        .logout()
        .map_err(|err| err.to_string())?;
    for client in clients.iter().skip(1) {
        let _ = client.lock().unwrap().logout();
    }
    reload_daemon_auth(cfg)?;
    Ok(state)
}

fn reload_daemon_auth(cfg: &Arc<Mutex<AppConfig>>) -> Result<(), String> {
    let addr = cfg.lock().unwrap().daemon_addr.clone();
    send_request(&addr, &RpcRequest::ReloadAuth)
        .map(|_| ())
        .map_err(|err| format!("YouTube login was saved, but playback could not reload it: {err}"))
}

fn make_client_from_cfg(cfg: &AppConfig) -> Result<SoundCloudClient, String> {
    let mut client = SoundCloudClient::new(Ql::parse(&cfg.quality));
    client.set_cookie_header(cfg.cookie_header().map_err(|err| err.to_string())?);
    client.set_auth_user(cfg.youtube_auth_user.clone());
    Ok(client)
}

fn start_sc(
    sc: Arc<Mutex<SoundCloudClient>>,
    playback_sc: Arc<Mutex<SoundCloudClient>>,
    paths: AppPaths,
    cfg: Arc<Mutex<AppConfig>>,
) -> ScSrv {
    let (tx, rx) = mpsc::channel::<ScReq>();
    let (etx, erx) = mpsc::channel::<ScEvt>();
    thread::spawn(move || {
        let lyrics = LyricsClient::new(paths.clone());
        while let Ok(cmd) = rx.recv() {
            match cmd {
                ScReq::Init => {
                    let mut client = sc.lock().unwrap();
                    let st = client.state();
                    let _ = etx.send(ScEvt::State(st));
                    let res = client.account_feed(28, 12).map_err(|e| e.to_string());
                    let _ = etx.send(ScEvt::View("Home".to_string(), ViewKind::Generic, res));
                }
                ScReq::Home => {
                    let res = sc
                        .lock()
                        .unwrap()
                        .account_feed(28, 12)
                        .map_err(|e| e.to_string());
                    let _ = etx.send(ScEvt::View("Home".to_string(), ViewKind::Generic, res));
                }
                ScReq::Library => {
                    let res = sc
                        .lock()
                        .unwrap()
                        .library_playlists(40)
                        .map_err(|e| e.to_string());
                    let _ = etx.send(ScEvt::View(
                        "My Playlists".to_string(),
                        ViewKind::Generic,
                        res,
                    ));
                }
                ScReq::Browse(id, title, hint) => {
                    let res = sc
                        .lock()
                        .unwrap()
                        .browse_page(&id, 120)
                        .map_err(|e| e.to_string());
                    match res {
                        Ok((resolved_title, items)) => {
                            if items.is_empty() {
                                let _ = etx.send(ScEvt::View(
                                    title,
                                    ViewKind::Generic,
                                    Err("No playable items found".to_string()),
                                ));
                                continue;
                            }
                            let view_title = if resolved_title.trim().is_empty() {
                                title
                            } else {
                                resolved_title
                            };
                            let _ = etx.send(ScEvt::View(
                                view_title,
                                view_kind_from_browse_hint(hint),
                                Ok(items),
                            ));
                        }
                        Err(err) => {
                            let _ = etx.send(ScEvt::View(title, ViewKind::Generic, Err(err)));
                        }
                    }
                }
                ScReq::ResolveCollection(id, title, kind, action) => {
                    let res = sc
                        .lock()
                        .unwrap()
                        .browse_page(&id, 120)
                        .map(|(resolved_title, items)| {
                            let view_title = if resolved_title.trim().is_empty() {
                                title.clone()
                            } else {
                                resolved_title
                            };
                            (view_title, items)
                        })
                        .map_err(|e| e.to_string());
                    match res {
                        Ok((view_title, items)) => {
                            if items.is_empty() {
                                let _ = etx.send(ScEvt::Collection(
                                    title,
                                    kind,
                                    action,
                                    Err("No playable items found".to_string()),
                                ));
                                continue;
                            }
                            let _ =
                                etx.send(ScEvt::Collection(view_title, kind, action, Ok(items)));
                        }
                        Err(err) => {
                            let _ = etx.send(ScEvt::Collection(title, kind, action, Err(err)));
                        }
                    }
                }
                ScReq::Search(q) => {
                    let res = sc
                        .lock()
                        .unwrap()
                        .search_catalog(&q, 48)
                        .map_err(|e| e.to_string());
                    let st = sc.lock().unwrap().state();
                    let _ = etx.send(ScEvt::View(
                        format!("Search: {}", q),
                        ViewKind::Generic,
                        res,
                    ));
                    let _ = etx.send(ScEvt::State(st));
                }
                ScReq::Suggest(q) => {
                    let res = sc
                        .lock()
                        .unwrap()
                        .search_suggestions(&q, 8)
                        .map_err(|e| e.to_string());
                    let _ = etx.send(ScEvt::Suggest(q, res));
                }
                ScReq::Login => {
                    let clients = [sc.clone(), playback_sc.clone()];
                    let res = youtube_login_window(&paths)
                        .map_err(|e| e.to_string())
                        .and_then(|session| apply_auth_session(&clients, &cfg, &paths, session));
                    match res {
                        Ok(st) => {
                            let _ = etx.send(ScEvt::State(st));
                            let res = sc
                                .lock()
                                .unwrap()
                                .account_feed(28, 12)
                                .map_err(|e| e.to_string());
                            let _ =
                                etx.send(ScEvt::View("Home".to_string(), ViewKind::Generic, res));
                        }
                        Err(e) => {
                            let mut st = sc.lock().unwrap().state();
                            st.msg = Some(e);
                            let _ = etx.send(ScEvt::State(st));
                        }
                    }
                }
                ScReq::Logout => {
                    let clients = [sc.clone(), playback_sc.clone()];
                    let res = clear_auth_session(&clients, &cfg, &paths);
                    match res {
                        Ok(st) => {
                            let _ = etx.send(ScEvt::State(st));
                            let res = sc
                                .lock()
                                .unwrap()
                                .account_feed(28, 12)
                                .map_err(|e| e.to_string());
                            let _ =
                                etx.send(ScEvt::View("Home".to_string(), ViewKind::Generic, res));
                        }
                        Err(e) => {
                            let mut st = sc.lock().unwrap().state();
                            st.msg = Some(e);
                            let _ = etx.send(ScEvt::State(st));
                        }
                    }
                }
                ScReq::Art(key, url) => {
                    let dat = sc.lock().unwrap().art(&url).map_err(|e| e.to_string());
                    let _ = etx.send(ScEvt::Art(key, dat));
                }
                ScReq::Lyrics(track) => {
                    let res = lyrics.lookup_track(&track).map_err(|err| err.to_string());
                    let _ = etx.send(ScEvt::Lyrics(track.id.clone(), res));
                }
                ScReq::LikeTrack(track) => {
                    let res = track
                        .remote_video_id()
                        .ok_or_else(|| "selected track is not a YouTube song".to_string())
                        .and_then(|video_id| {
                            sc.lock()
                                .unwrap()
                                .like_song(video_id)
                                .map_err(|err| err.to_string())
                        })
                        .map(|_| format!("liked '{}' on YouTube Music", track.title));
                    let _ = etx.send(ScEvt::Notice(match res {
                        Ok(msg) => msg,
                        Err(err) => err,
                    }));
                }
                ScReq::DownloadTracks(tracks) => {
                    let cfg_snapshot = cfg.lock().unwrap().clone();
                    let paths_clone = paths.clone();
                    let etx_clone = etx.clone();
                    std::thread::spawn(move || {
                        let out_dir = cfg_snapshot.effective_downloads_dir(&paths_clone);
                        let res = make_client_from_cfg(&cfg_snapshot).and_then(|mut client| {
                            let total = tracks.len();
                            for track in &tracks {
                                download_track(track, &mut client, DownloadFormat::M4a, &out_dir)
                                    .map_err(|err| err.to_string())?;
                            }
                            Ok(format!(
                                "downloaded {} item(s) to {}",
                                total,
                                out_dir.display()
                            ))
                        });
                        let _ = etx_clone.send(ScEvt::Notice(match res {
                            Ok(msg) => msg,
                            Err(err) => err,
                        }));
                    });
                }
                ScReq::DownloadCollection(id, fallback_title) => {
                    let cfg_snapshot = cfg.lock().unwrap().clone();
                    let paths_clone = paths.clone();
                    let etx_clone = etx.clone();
                    std::thread::spawn(move || {
                        let out_dir = cfg_snapshot.effective_downloads_dir(&paths_clone);
                        let res = make_client_from_cfg(&cfg_snapshot).and_then(|mut client| {
                            let (title, items) = client
                                .browse_page(&id, 200)
                                .map_err(|err| err.to_string())?;
                            let playable = items
                                .into_iter()
                                .filter(|track| {
                                    track.is_playable_remote() && track.acc != Some(Acc::Block)
                                })
                                .collect::<Vec<_>>();
                            if playable.is_empty() {
                                return Err(
                                    "no playable tracks were found in that collection".into()
                                );
                            }
                            let total = playable.len();
                            for track in &playable {
                                download_track(track, &mut client, DownloadFormat::M4a, &out_dir)
                                    .map_err(|err| err.to_string())?;
                            }
                            Ok(format!(
                                "downloaded {} track(s) from {} to {}",
                                total,
                                if title.trim().is_empty() {
                                    fallback_title
                                } else {
                                    title
                                },
                                out_dir.display()
                            ))
                        });
                        let _ = etx_clone.send(ScEvt::Notice(match res {
                            Ok(msg) => msg,
                            Err(err) => err,
                        }));
                    });
                }
            }
        }
    });
    ScSrv { tx, rx: erx }
}

fn draw_ui(f: &mut Frame, app: &mut App) {
    let size = f.area();
    app.art_box = None;
    app.logo_box = None;
    f.render_widget(
        Block::default().style(
            Style::default()
                .bg(Color::Rgb(20, 25, 31))
                .fg(Color::Rgb(214, 220, 229)),
        ),
        size,
    );
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(2),
        ])
        .split(size);

    draw_head(f, app, root[0]);
    if app.overlay_active() {
        draw_list_box(f, app, root[1]);
    } else {
        let body = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(62), Constraint::Percentage(38)])
            .split(root[1]);
        let right = Layout::default()
            .direction(Direction::Vertical)
            .constraints(if app.show_viz {
                [
                    Constraint::Percentage(38),
                    Constraint::Percentage(24),
                    Constraint::Percentage(38),
                ]
            } else {
                [
                    Constraint::Percentage(44),
                    Constraint::Percentage(31),
                    Constraint::Percentage(25),
                ]
            })
            .split(body[1]);
        draw_list_box(f, app, body[0]);
        draw_art_box(f, app, right[0]);
        draw_info_box(f, app, right[1]);
        draw_tail_box(f, app, right[2]);
    }
    draw_foot(f, app, root[2]);

    if app.show_help || app.show_dev || app.show_fld || app.show_lyrics {
        draw_overlay_backdrop(f, size);
    }
    if app.show_help {
        draw_help(f, app, size);
    }
    if app.show_dev {
        draw_dev(f, app, size);
    }
    if app.show_fld {
        draw_fld(f, app, size);
    }
    if app.show_lyrics {
        draw_lyrics(f, app, size);
    }
    if app.inp {
        draw_inp(f, app, size);
    }
}

fn draw_overlay_backdrop(f: &mut Frame, area: Rect) {
    f.render_widget(Clear, area);
    f.render_widget(
        Block::default().style(Style::default().bg(Color::Rgb(18, 22, 28))),
        area,
    );
}

fn draw_head(f: &mut Frame, app: &App, area: Rect) {
    let md = if app.md == Mode::Local {
        Span::styled(
            " LOCAL ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Rgb(117, 214, 255))
                .bold(),
        )
    } else {
        Span::styled(" LOCAL ", Style::default().fg(Color::Rgb(104, 113, 124)))
    };
    let sc = if app.md == Mode::Sc {
        Span::styled(
            " YOUTUBE ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Rgb(255, 131, 116))
                .bold(),
        )
    } else {
        Span::styled(" YOUTUBE ", Style::default().fg(Color::Rgb(104, 113, 124)))
    };
    let auth = if app.sc_info.ready {
        if app.sc_info.user {
            format!(
                "signed in as {}",
                app.sc_info.name.clone().unwrap_or_else(|| "user".into())
            )
        } else {
            "youtube ready".to_string()
        }
    } else {
        "youtube unavailable".to_string()
    };
    let autoplay = if app.autoplay {
        "autoplay on"
    } else {
        "autoplay off"
    };
    let q = if app.inp {
        format!("  / {}", app.qry)
    } else if app.sc_busy {
        "  loading...".to_string()
    } else {
        String::new()
    };
    let line = Line::from(vec![
        md,
        Span::raw(" "),
        sc,
        Span::raw("   "),
        Span::styled(
            format!("YTuff :: {}", app.sc_title),
            Style::default().fg(Color::Rgb(240, 244, 250)).bold(),
        ),
        Span::raw("   "),
        Span::styled(auth, Style::default().fg(Color::Rgb(170, 178, 190))),
        Span::raw("   "),
        Span::styled(
            autoplay,
            Style::default().fg(if app.autoplay {
                Color::Rgb(138, 219, 109)
            } else {
                Color::Rgb(104, 113, 124)
            }),
        ),
        Span::raw("   "),
        Span::styled(
            format!(" {} HELP ", app.keybindings.primary_label(Action::Help)),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Rgb(238, 204, 100))
                .bold(),
        ),
        Span::raw(q),
    ]);
    let p = Paragraph::new(line)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .style(Style::default().bg(Color::Rgb(24, 31, 39)))
                .border_style(Style::default().fg(Color::Rgb(92, 104, 116))),
        )
        .alignment(Alignment::Left);
    f.render_widget(p, area);
}

fn draw_list_box(f: &mut Frame, app: &mut App, area: Rect) {
    let ids = app.list_ids();
    let trs = app.core.tracks_of(&ids);
    let cur = app.core.cur_id();
    let mut items = Vec::new();
    for (i, tr) in trs.iter().enumerate() {
        let mut txt = if tr.is_remote_browse() {
            format!("{:>3}. [{}] {} - {}", i + 1, tr.tag(), tr.title, tr.who())
        } else {
            let dur = tr
                .dur
                .map(|v| format!("{:02}:{:02}", v / 60, v % 60))
                .unwrap_or_else(|| "--:--".to_string());
            format!(
                "{:>3}. [{}] {} - {} [{}]",
                i + 1,
                tr.tag(),
                tr.title,
                tr.who(),
                dur
            )
        };
        if tr.is_playable_remote() && !tr.acc_tag().is_empty() {
            txt.push_str(&format!(" <{}>", tr.acc_tag()));
        } else if tr.is_remote_browse() {
            txt.push_str(if tr.is_artist_browse() {
                " <artist>"
            } else if tr.is_album_browse() {
                " <album>"
            } else {
                " <open>"
            });
        }
        let mut st = Style::default();
        if cur.as_ref() == Some(&tr.id) {
            st = st
                .fg(Color::Rgb(170, 255, 170))
                .add_modifier(Modifier::BOLD);
        }
        items.push(ListItem::new(txt).style(st));
    }
    if items.is_empty() {
        let kb = &app.keybindings;
        let empty = match app.md {
            Mode::Local => format!(
                "No local tracks found. Add a folder with --path or press {} to search.",
                kb.primary_label(Action::Search)
            ),
            Mode::Sc if app.sc_busy => "Searching YouTube Music...".to_string(),
            Mode::Sc if app.sc_info.user => format!(
                "Press {} for Home, {} for My Playlists, {} to search, {} to open playlists.",
                kb.primary_label(Action::YoutubeHome),
                kb.primary_label(Action::AccountPlaylists),
                kb.primary_label(Action::Search),
                kb.primary_label(Action::PlayOrOpen),
            ),
            Mode::Sc => format!(
                "Press {} for Home, {} to search, or sign in with {} for account playlists.",
                kb.primary_label(Action::YoutubeHome),
                kb.primary_label(Action::Search),
                kb.primary_label(Action::YoutubeLogin),
            ),
        };
        items.push(ListItem::new(empty).style(Style::default().fg(Color::Rgb(104, 113, 124))));
    }

    let ttl = match app.md {
        Mode::Local if app.lres_on => format!(" Search ({}) ", ids.len()),
        Mode::Local => format!(" Library ({}) ", ids.len()),
        Mode::Sc => format!(" {} ({}) ", app.sc_title, ids.len()),
    };
    let br = if app.md == Mode::Sc {
        Color::LightRed
    } else {
        Color::Cyan
    };
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(ttl)
                .style(Style::default().bg(Color::Rgb(27, 34, 42)))
                .border_style(Style::default().fg(br)),
        )
        .highlight_style(
            Style::default()
                .bg(Color::Rgb(38, 46, 57))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");

    let st = match app.md {
        Mode::Local if app.lres_on => &mut app.res_st,
        Mode::Local => &mut app.lib_st,
        Mode::Sc => &mut app.sc_st,
    };
    f.render_stateful_widget(list, area, st);
}

fn draw_art_box(f: &mut Frame, app: &mut App, area: Rect) {
    let ttl = " Artwork ";
    let br = if app.md == Mode::Sc {
        Color::LightRed
    } else {
        Color::Yellow
    };
    let box_w = Block::default()
        .borders(Borders::ALL)
        .title(ttl)
        .style(Style::default().bg(Color::Rgb(27, 34, 42)))
        .border_style(Style::default().fg(br));
    f.render_widget(box_w, area);

    let inner = inner(area);
    if !app.img.on() {
        draw_art_hint(
            f,
            inner,
            &[
                "Artwork disabled",
                "set YTUFF_ART=blocks",
                "or set YTUFF_ART=kitty/wimg/sixel",
            ],
            Alignment::Left,
        );
    } else if app.art_key.is_none() {
        let msg = if app.md == Mode::Sc {
            "Select a YouTube item to show artwork"
        } else {
            "Artwork will appear here"
        };
        let renderer = format!("renderer: {}", app.img.renderer_label());
        let lines = [msg, renderer.as_str()];
        draw_art_hint(f, inner, &lines, Alignment::Center);
    }

    app.art_box = Some(inner);
    let lw = min(18, inner.width.saturating_sub(1)).max(8);
    let lh = min(4, inner.height.saturating_sub(1)).max(2);
    app.logo_box = Some(Rect {
        x: inner.x.saturating_add(inner.width.saturating_sub(lw)),
        y: inner.y,
        width: lw,
        height: lh,
    });
}

fn draw_art_hint(f: &mut Frame, area: Rect, lines: &[&str], alignment: Alignment) {
    if area.width < 6 || area.height < 2 || lines.is_empty() {
        return;
    }

    let max_width = lines
        .iter()
        .map(|line| line.len() as u16)
        .max()
        .unwrap_or(0)
        .saturating_add(2)
        .min(area.width);
    let height = (lines.len() as u16).min(area.height);
    let y = if matches!(alignment, Alignment::Center) {
        area.y
            .saturating_add(area.height.saturating_sub(height) / 2)
    } else {
        area.y.saturating_add(area.height.saturating_sub(height))
    };
    let rect = Rect {
        x: area.x,
        y,
        width: max_width.max(6),
        height,
    };
    let text = Text::from(
        lines
            .iter()
            .map(|line| {
                Line::from(Span::styled(
                    (*line).to_string(),
                    Style::default().fg(Color::Rgb(104, 113, 124)),
                ))
            })
            .collect::<Vec<_>>(),
    );
    let p = Paragraph::new(text)
        .alignment(alignment)
        .wrap(Wrap { trim: true });
    f.render_widget(p, rect);
}

fn draw_info_box(f: &mut Frame, app: &App, area: Rect) {
    let mut lines = Vec::new();
    if let Some(tr) = app.cur_track() {
        let buffering_elapsed = app
            .show_buffering_status
            .then(|| app.buffering_started.map(|started| started.elapsed()))
            .flatten();
        let (state_label, state_color) = if buffering_elapsed.is_some() {
            ("STARTING", Color::LightCyan)
        } else if app.playback_error.is_some() {
            ("ERROR", Color::LightRed)
        } else {
            playback_state_label(
                app.pb
                    .position_rx
                    .lock()
                    .unwrap()
                    .is_some_and(|(_, _, on)| on),
            )
        };
        lines.push(Line::from(Span::styled(
            format!(" {} ", state_label),
            Style::default()
                .fg(Color::Black)
                .bg(state_color)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            trim(&tr.title, area.width.saturating_sub(4) as usize),
            Style::default().fg(Color::Rgb(240, 244, 250)).bold(),
        )));
        lines.push(Line::from(Span::styled(
            tr.who(),
            Style::default().fg(Color::Rgb(170, 178, 190)),
        )));

        let src = if tr.is_sc() { "YTMusic" } else { "Local" };
        let vol = if app.vol == 0.0 {
            "Muted".to_string()
        } else {
            format!("{}%", (app.vol * 100.0) as i32)
        };
        let mut meta = vec![
            pill(src, Color::Magenta),
            Span::raw(" "),
            pill(&app.sc_info.ql.to_ascii_uppercase(), Color::Blue),
            Span::raw(" "),
            pill(
                &vol,
                if app.vol == 0.0 {
                    Color::Red
                } else {
                    Color::Green
                },
            ),
            Span::raw(" "),
            pill(
                if app.autoplay { "AUTOPLAY" } else { "MANUAL" },
                if app.autoplay {
                    Color::LightGreen
                } else {
                    Color::DarkGray
                },
            ),
            Span::raw(" "),
            pill(
                match app.repeat_mode {
                    RepeatMode::Off => "REPEAT OFF",
                    RepeatMode::All => "REPEAT ALL",
                    RepeatMode::One => "REPEAT ONE",
                },
                match app.repeat_mode {
                    RepeatMode::Off => Color::DarkGray,
                    RepeatMode::All => Color::LightBlue,
                    RepeatMode::One => Color::Yellow,
                },
            ),
            Span::raw(" "),
            pill(
                if app.shuffle_on {
                    "SHUFFLE ON"
                } else {
                    "SHUFFLE OFF"
                },
                if app.shuffle_on {
                    Color::LightCyan
                } else {
                    Color::DarkGray
                },
            ),
        ];
        if tr.is_sc() {
            let acc = match tr.acc {
                Some(Acc::Play) => ("PLAY", Color::LightGreen),
                Some(Acc::Prev) => ("PREVIEW", Color::Yellow),
                Some(Acc::Block) => ("BLOCKED", Color::Red),
                None => ("UNKNOWN", Color::DarkGray),
            };
            meta.push(Span::raw(" "));
            meta.push(pill(acc.0, acc.1));
        }
        lines.push(Line::from(meta));

        if let Some(elapsed) = buffering_elapsed {
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled(
                    buffering_spinner(elapsed),
                    Style::default().fg(Color::LightCyan).bold(),
                ),
                Span::raw(" "),
                Span::styled(
                    buffering_elapsed_label(elapsed),
                    Style::default().fg(Color::Rgb(229, 234, 241)).bold(),
                ),
            ]));
            lines.push(Line::from(Span::styled(
                "Resolving the stream and filling the audio buffer",
                Style::default().fg(Color::Rgb(170, 178, 190)),
            )));
        } else if let Some(error) = app.playback_error.as_deref() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "Playback failed",
                Style::default().fg(Color::LightRed).bold(),
            )));
            lines.push(Line::from(Span::styled(
                error,
                Style::default().fg(Color::Rgb(255, 170, 160)),
            )));
        } else if let Some((cur, tot, on)) = *app.pb.position_rx.lock().unwrap() {
            lines.push(Line::from(""));
            let shown_total = if tot == 0 { tr.dur.unwrap_or(0) } else { tot };
            lines.push(Line::from(vec![
                Span::styled(
                    if on { ">" } else { "||" },
                    Style::default()
                        .fg(if on { Color::LightGreen } else { Color::Yellow })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(
                    format!("{} / {}", clock(cur), clock_total(shown_total)),
                    Style::default().fg(Color::Rgb(229, 234, 241)),
                ),
            ]));
            lines.push(Line::from(Span::styled(
                bar(cur, shown_total, area.width.saturating_sub(4) as usize),
                Style::default().fg(Color::Rgb(255, 131, 116)),
            )));
        }

        if tr.is_sc() {
            if let Some(link) = tr.link {
                lines.push(Line::from(""));
                lines.push(Line::from(vec![
                    Span::styled("Link ", Style::default().fg(Color::Rgb(104, 113, 124))),
                    Span::styled(
                        trim(&link, area.width.saturating_sub(9) as usize),
                        Style::default().fg(Color::Rgb(170, 178, 190)),
                    ),
                ]));
            }
        }
    } else {
        lines.push(Line::from(Span::styled(
            "Nothing Playing",
            Style::default().fg(Color::Rgb(104, 113, 124)).bold(),
        )));
        lines.push(Line::from(Span::styled(
            "Pick a track to light this up.",
            Style::default().fg(Color::Rgb(170, 178, 190)),
        )));
    }

    if let Some(sel) = app.sel_art() {
        if app.cur_track().as_ref().map(|track| track.id.as_str()) != Some(sel.id.as_str()) {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "Selected",
                Style::default().fg(Color::Rgb(170, 178, 190)).bold(),
            )));
            lines.push(Line::from(Span::styled(
                trim(&sel.title, area.width.saturating_sub(4) as usize),
                Style::default().fg(Color::Rgb(240, 244, 250)),
            )));
            lines.push(Line::from(Span::styled(
                sel.who(),
                Style::default().fg(Color::Rgb(170, 178, 190)),
            )));
            let kb = &app.keybindings;
            if sel.is_remote_browse() {
                let hint = if sel.is_artist_browse() {
                    format!(
                        "Press {} to open this artist page",
                        kb.primary_label(Action::PlayOrOpen)
                    )
                } else {
                    format!(
                        "Press {} to open it, {} to play it, or {} to queue it",
                        kb.primary_label(Action::PlayOrOpen),
                        kb.primary_label(Action::PlayCollection),
                        kb.primary_label(Action::QueueCollection),
                    )
                };
                lines.push(Line::from(Span::styled(
                    hint,
                    Style::default().fg(Color::Rgb(104, 113, 124)),
                )));
            } else if matches!(app.sc_view_kind, ViewKind::Collection(_))
                && sel.is_playable_remote()
            {
                lines.push(Line::from(Span::styled(
                    format!(
                        "{} plays from here and queues the rest of this collection",
                        kb.primary_label(Action::PlayOrOpen)
                    ),
                    Style::default().fg(Color::Rgb(104, 113, 124)),
                )));
            }
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Recent",
        Style::default().fg(Color::Rgb(170, 178, 190)).bold(),
    )));
    for tr in app
        .core
        .tracks_of(&app.core.hist_ids().into_iter().take(3).collect::<Vec<_>>())
    {
        lines.push(Line::from(Span::raw(format!(
            "{} {}",
            tr.tag(),
            trim(&tr.title, 26)
        ))));
    }

    let p = Paragraph::new(Text::from(lines))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Player ")
                .style(Style::default().bg(Color::Rgb(27, 34, 42)))
                .border_style(Style::default().fg(Color::Rgb(220, 196, 110))),
        )
        .wrap(Wrap { trim: true });
    f.render_widget(p, area);
}

fn draw_tail_box(f: &mut Frame, app: &mut App, area: Rect) {
    if app.show_viz && area.height > 8 {
        let sp = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(66), Constraint::Percentage(34)])
            .split(area);
        draw_viz(f, app, sp[0]);
        draw_q(f, app, sp[1]);
    } else if app.show_viz {
        draw_viz(f, app, area);
    } else {
        draw_q(f, app, area);
    }
}

fn draw_q(f: &mut Frame, app: &mut App, area: Rect) {
    let ids = app.core.q_ids();
    let trs = app.core.tracks_of(&ids);
    let mut items = Vec::new();
    for (i, tr) in trs.iter().enumerate() {
        items.push(ListItem::new(format!(
            "{:>2}. [{}] {} - {}",
            i + 1,
            tr.tag(),
            tr.title,
            tr.who()
        )));
    }
    if items.is_empty() {
        items.push(ListItem::new("Queue is empty").style(Style::default().fg(Color::DarkGray)));
    }
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Queue ({}) ", ids.len()))
                .style(Style::default().bg(Color::Rgb(27, 34, 42)))
                .border_style(Style::default().fg(Color::Rgb(116, 188, 255))),
        )
        .highlight_style(Style::default().bg(Color::Rgb(38, 46, 57)))
        .highlight_symbol("> ");
    f.render_stateful_widget(list, area, &mut app.q_st);
}

fn draw_viz(f: &mut Frame, app: &App, area: Rect) {
    let cols = app.viz.len().min(area.width.saturating_sub(3) as usize);
    let h = area.height.saturating_sub(2) as usize;
    let mut lines = Vec::new();
    for row in 0..h {
        let top = h.saturating_sub(1 + row);
        let thr = top as f32 / h.max(1) as f32;
        let mut spans = Vec::new();
        for i in 0..cols {
            let v = app.viz[i];
            let ch = if v >= thr { "█" } else { " " };
            let col = if i < cols / 4 {
                Color::LightRed
            } else if i < cols / 2 {
                Color::Yellow
            } else if i < cols * 3 / 4 {
                Color::Green
            } else {
                Color::Cyan
            };
            spans.push(Span::styled(ch, Style::default().fg(col)));
        }
        lines.push(Line::from(spans));
    }
    let p = Paragraph::new(Text::from(lines)).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Visualizer ")
            .style(Style::default().bg(Color::Rgb(27, 34, 42)))
            .border_style(Style::default().fg(Color::Rgb(126, 221, 94))),
    );
    f.render_widget(p, area);
}

fn draw_foot(f: &mut Frame, app: &App, area: Rect) {
    let msg = app.msg.as_ref().map(|(v, _)| v.as_str()).unwrap_or("");
    let kb = &app.keybindings;
    let line = Line::from(vec![
        hot(&kb.primary_label(Action::Help)),
        Span::raw(" help  "),
        hot(&kb.primary_label(Action::SwitchMode)),
        Span::raw(" mode  "),
        hot(&kb.primary_label(Action::Search)),
        Span::raw(" search  "),
        hot(&kb.primary_label(Action::PlayOrOpen)),
        Span::raw(" play  "),
        hot(&kb.primary_label(Action::AddToQueue)),
        Span::raw(" queue  "),
        hot(&kb.primary_label(Action::LikeTrack)),
        Span::raw(" like  "),
        hot(&kb.primary_label(Action::ClearQueue)),
        Span::raw(" clear queue  "),
        hot(&format!(
            "{}/{}",
            kb.primary_label(Action::PlayCollection),
            kb.primary_label(Action::QueueCollection)
        )),
        Span::raw(" play/queue collection  "),
        hot(&kb.primary_label(Action::ToggleAutoplay)),
        Span::raw(" autoplay  "),
        hot(&format!(
            "{}/{}",
            kb.primary_label(Action::CycleRepeat),
            kb.primary_label(Action::ToggleShuffle)
        )),
        Span::raw(" repeat/shuffle  "),
        hot(&format!(
            "{}/{}",
            kb.primary_label(Action::YoutubeHome),
            kb.primary_label(Action::AccountPlaylists)
        )),
        Span::raw(" home/library  "),
        hot(&kb.primary_label(Action::YoutubeLogin)),
        Span::raw(" login  "),
        hot(&kb.primary_label(Action::YoutubeLogout)),
        Span::raw(" sign out  "),
        hot(&kb.primary_label(Action::OpenLink)),
        Span::raw(" open  "),
        hot(&kb.primary_label(Action::PreviewArt)),
        Span::raw(" art preview  "),
        hot(&kb.primary_label(Action::Lyrics)),
        Span::raw(" lyrics  "),
        hot(&kb.primary_label(Action::Download)),
        Span::raw(" download  "),
        hot(&kb.primary_label(Action::Quit)),
        Span::raw(" quit  "),
        Span::styled(msg, Style::default().fg(Color::Green)),
    ]);
    let p = Paragraph::new(line).alignment(Alignment::Center).block(
        Block::default()
            .borders(Borders::ALL)
            .style(Style::default().bg(Color::Rgb(24, 31, 39)))
            .border_style(Style::default().fg(Color::Rgb(92, 104, 116))),
    );
    f.render_widget(p, area);
}

fn build_help_lines(keybindings: &Keybindings, two_columns: bool) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if !keybindings.warnings().is_empty() {
        lines.push(Line::from(Span::styled(
            "Config Warnings",
            Style::default().fg(Color::LightRed).bold(),
        )));
        for warning in keybindings.warnings() {
            lines.push(Line::from(Span::styled(
                format!("! {warning}"),
                Style::default().fg(Color::Yellow),
            )));
        }
        lines.push(Line::from(""));
    }
    lines.extend([
        Line::from(Span::styled(
            "YTuff Keys",
            Style::default().fg(Color::Cyan).bold(),
        )),
        Line::from(""),
    ]);

    let entries = Action::ALL
        .iter()
        .map(|&action| (keybindings.label(action), action.description()))
        .collect::<Vec<_>>();

    if two_columns {
        let half = entries.len().div_ceil(2);
        for i in 0..half {
            let (left_key, left_desc) = &entries[i];
            let mut spans = vec![
                Span::styled(
                    format!("{left_key:<13} "),
                    Style::default().fg(Color::Rgb(238, 204, 100)).bold(),
                ),
                Span::raw(format!("{left_desc:<31}")),
            ];
            if let Some((right_key, right_desc)) = entries.get(i + half) {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(
                    format!("{right_key:<13} "),
                    Style::default().fg(Color::Rgb(238, 204, 100)).bold(),
                ));
                spans.push(Span::raw(*right_desc));
            }
            lines.push(Line::from(spans));
        }
    } else {
        for (key, desc) in entries {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{key:<14} "),
                    Style::default().fg(Color::Rgb(238, 204, 100)).bold(),
                ),
                Span::raw(desc),
            ]));
        }
    }

    let login_key = keybindings.label(Action::YoutubeLogin);
    let logout_key = keybindings.label(Action::YoutubeLogout);
    let quit_key = keybindings.label(Action::Quit);
    let tray_key = keybindings.label(Action::MinimizeToTray);

    lines.extend([
        Line::from("Tab           Accept selected live suggestion in YouTube search"),
        Line::from("Esc           Close overlay or cancel search input"),
        Line::from("right artwork = now playing"),
        Line::from(""),
        Line::from(Span::styled(
            "CLI / Auth",
            Style::default().fg(Color::Yellow).bold(),
        )),
        Line::from(format!(
            "{login_key} opens a dedicated YouTube Music login window on Windows or Linux"
        )),
        Line::from(format!(
            "{logout_key} clears the current in-app YouTube session"
        )),
        Line::from("personalized home and library playlists use the captured session"),
        Line::from("use: ytuff auth cookie-file <cookies.txt>"),
        Line::from("or : ytuff auth cookie-header \"SID=...; SAPISID=...\""),
        Line::from("or : ytuff auth headers-file <headers.json>"),
        Line::from("or : ytuff auth login"),
        Line::from("lyrics  : ytuff lyrics [--cached] [--json]"),
        Line::from("download: ytuff download <url> --format m4a|mp3"),
        Line::from("control : ytuff status | play | pause | next"),
        Line::from(format!(
            "{quit_key} or Esc closes overlays, {quit_key} quits app, {tray_key} minimizes to tray"
        )),
    ]);

    lines
}

fn wrapped_line_count(lines: &[Line<'_>], width: u16) -> usize {
    let max_w = width as usize;
    if max_w == 0 {
        return lines.len();
    }
    lines
        .iter()
        .map(|line| {
            let mut rows = 0usize;
            let mut line_has_content = false;
            let mut line_width = 0usize;
            let mut word_width = 0usize;
            let mut ws_widths: VecDeque<usize> = VecDeque::new();
            let mut ws_total = 0usize;
            let mut non_ws_prev = false;
            let mut utf8_buf = [0u8; 4];

            for ch in line.spans.iter().flat_map(|s| s.content.chars()) {
                let is_ws = ch.is_whitespace();
                let sym_w = Span::raw(&*ch.encode_utf8(&mut utf8_buf)).width();
                if sym_w > max_w {
                    continue;
                }

                let word_found = non_ws_prev && is_ws;
                let trimmed_overflow = !line_has_content && word_width + sym_w > max_w;
                let ws_overflow = !line_has_content && ws_total + sym_w > max_w;

                if word_found || trimmed_overflow || ws_overflow {
                    if line_has_content {
                        line_width += ws_total;
                    }
                    if word_width > 0 {
                        line_has_content = true;
                        line_width += word_width;
                    }
                    ws_widths.clear();
                    ws_total = 0;
                    word_width = 0;
                }

                let line_full = line_width >= max_w;
                let pending_word_overflow =
                    sym_w > 0 && line_width + ws_total + word_width >= max_w;

                if line_full || pending_word_overflow {
                    let mut remaining = max_w.saturating_sub(line_width);
                    rows += 1;
                    line_has_content = false;
                    line_width = 0;

                    while let Some(&w) = ws_widths.front() {
                        if w > remaining {
                            break;
                        }
                        ws_total -= w;
                        remaining -= w;
                        ws_widths.pop_front();
                    }

                    if is_ws && ws_widths.is_empty() {
                        continue;
                    }
                }

                if is_ws {
                    ws_total += sym_w;
                    ws_widths.push_back(sym_w);
                } else {
                    word_width += sym_w;
                }
                non_ws_prev = !is_ws;
            }

            if !line_has_content && word_width == 0 && ws_total > 0 {
                rows += 1;
            }
            if line_has_content || word_width > 0 {
                rows += 1;
            }
            rows.max(1)
        })
        .sum()
}

fn draw_help(f: &mut Frame, app: &mut App, area: Rect) {
    let box_a = centered(area, 82, 86);
    let two_columns = box_a.width >= 96;
    let lines = build_help_lines(&app.keybindings, two_columns);
    let inner_w = box_a.width.saturating_sub(2);
    let inner_h = box_a.height.saturating_sub(2) as usize;
    let max_scroll = wrapped_line_count(&lines, inner_w).saturating_sub(inner_h) as u16;
    app.help_max_scroll = max_scroll;
    app.help_scroll = app.help_scroll.min(max_scroll);
    let scroll = app.help_scroll;
    let title = if max_scroll > 0 {
        " Help (Up/Down scroll) "
    } else {
        " Help "
    };
    let p = Paragraph::new(Text::from(lines))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .style(Style::default().bg(Color::Rgb(24, 31, 39)))
                .border_style(Style::default().fg(Color::Rgb(117, 214, 255))),
        )
        .scroll((scroll, 0))
        .wrap(Wrap { trim: true });
    f.render_widget(Clear, box_a);
    f.render_widget(p, box_a);
}

fn draw_lyrics(f: &mut Frame, app: &App, area: Rect) {
    let box_a = centered(area, 74, 82);
    let title = app
        .cur_track()
        .map(|track| {
            format!(
                " Lyrics | {} - {} ",
                trim(&track.title, 24),
                trim(&track.who(), 20)
            )
        })
        .unwrap_or_else(|| " Lyrics ".to_string());

    let body = if let Some(track) = app.cur_track() {
        if app.lyrics_loading && !app.lyrics_ready {
            format!("Loading lyrics for {}\n", track.title)
        } else if let Some(doc) = app.lyrics_doc.as_ref() {
            if doc.instrumental {
                "instrumental".to_string()
            } else if let Some(synced) = doc.synced.as_deref() {
                synced.to_string()
            } else if let Some(plain) = doc.plain.as_deref() {
                plain.to_string()
            } else {
                "lyrics unavailable".to_string()
            }
        } else if app.lyrics_ready {
            format!("No lyrics found for {}\n", track.title)
        } else {
            format!("Loading lyrics for {}\n", track.title)
        }
    } else {
        "Nothing is playing right now.".to_string()
    };

    let p = Paragraph::new(body)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .style(Style::default().bg(Color::Rgb(24, 31, 39)))
                .border_style(Style::default().fg(Color::Rgb(117, 214, 255))),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(Clear, box_a);
    f.render_widget(p, box_a);
}

fn draw_dev(f: &mut Frame, app: &mut App, area: Rect) {
    let box_a = centered(area, 52, 60);
    let items = app
        .devs
        .iter()
        .map(|(name, cur)| {
            let txt = if *cur {
                format!("* {}", name)
            } else {
                format!("  {}", name)
            };
            let st = if *cur {
                Style::default().fg(Color::Green).bold()
            } else {
                Style::default()
            };
            ListItem::new(txt).style(st)
        })
        .collect::<Vec<_>>();
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Devices ")
                .border_style(Style::default().fg(Color::Magenta)),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");
    f.render_widget(Clear, box_a);
    f.render_stateful_widget(list, box_a, &mut app.dev_st);
}

fn draw_fld(f: &mut Frame, app: &mut App, area: Rect) {
    let box_a = centered(area, 62, 60);
    let ps = app.core.scan_paths.lock().unwrap();
    let mut items = ps
        .iter()
        .enumerate()
        .map(|(i, p)| ListItem::new(format!("{:>2}. {}", i + 1, p.to_string_lossy())))
        .collect::<Vec<_>>();
    if items.is_empty() {
        items.push(
            ListItem::new("No folders added yet").style(Style::default().fg(Color::DarkGray)),
        );
    } else {
        items.push(ListItem::new(""));
        items.push(ListItem::new("Enter search folder").style(Style::default().fg(Color::Green)));
        items.push(ListItem::new("a search all folders").style(Style::default().fg(Color::Green)));
        items.push(ListItem::new("d remove folder").style(Style::default().fg(Color::Yellow)));
    }
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Folders ({}) ", ps.len()))
                .border_style(Style::default().fg(Color::Yellow)),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");
    drop(ps);
    f.render_widget(Clear, box_a);
    f.render_stateful_widget(list, box_a, &mut app.fld_st);
}

fn draw_inp(f: &mut Frame, app: &App, area: Rect) {
    let sug_h = if app.md == Mode::Sc && !app.sc_sugs.is_empty() {
        36
    } else {
        18
    };
    let box_a = centered(area, 60, sug_h);
    let ttl = match app.md {
        Mode::Local => " Search Local ",
        Mode::Sc => " Search YouTube ",
    };
    let hint = match app.md {
        Mode::Local => "Find by title or artist",
        Mode::Sc => "Live suggestions from YouTube Music. Tab accepts a suggestion.",
    };
    let chunks = if app.md == Mode::Sc && !app.sc_sugs.is_empty() {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(5), Constraint::Min(4)])
            .split(box_a)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0)])
            .split(box_a)
    };

    let lines = vec![
        Line::from(Span::styled(
            hint,
            Style::default().fg(Color::Rgb(170, 178, 190)),
        )),
        Line::from(""),
        Line::from(Span::styled(
            format!("> {}", app.qry),
            Style::default().fg(Color::Rgb(238, 204, 100)).bold(),
        )),
    ];
    let p = Paragraph::new(Text::from(lines))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(ttl)
                .style(Style::default().bg(Color::Rgb(24, 31, 39)))
                .border_style(Style::default().fg(Color::Rgb(220, 196, 110))),
        )
        .wrap(Wrap { trim: true });
    f.render_widget(Clear, box_a);
    f.render_widget(p, chunks[0]);

    if app.md == Mode::Sc && !app.sc_sugs.is_empty() && chunks.len() > 1 {
        let items = app
            .sc_sugs
            .iter()
            .enumerate()
            .map(|(index, item)| {
                ListItem::new(format!("{:>2}. {}", index + 1, item))
                    .style(Style::default().fg(Color::Rgb(229, 234, 241)))
            })
            .collect::<Vec<_>>();
        let list = List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Suggestions ")
                    .style(Style::default().bg(Color::Rgb(27, 34, 42)))
                    .border_style(Style::default().fg(Color::Rgb(117, 214, 255))),
            )
            .highlight_style(
                Style::default()
                    .bg(Color::Rgb(38, 46, 57))
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("> ");
        let mut state = app.sc_sug_st.clone();
        f.render_stateful_widget(list, chunks[1], &mut state);
    }
}

fn preview_bytes_with_wimg(bytes: &[u8]) -> anyhow::Result<()> {
    let ext = guessed_image_ext(bytes);
    let path = temp_preview_path(ext);
    fs::write(&path, bytes)?;

    let run = || -> anyhow::Result<()> {
        print!("\x1b[2J\x1b[H\x1b[?25h");
        io::stdout().flush()?;

        let status = Command::new(wimg_command()).arg(&path).status()?;
        if !status.success() {
            anyhow::bail!("wimg exited with status {}", status);
        }

        println!();
        println!("Press any key to return...");
        io::stdout().flush()?;

        loop {
            if event::poll(Duration::from_millis(100))? {
                if matches!(
                    event::read()?,
                    CEvent::Key(key) if key.kind == KeyEventKind::Press
                ) {
                    break;
                }
            }
        }
        Ok(())
    };

    let res = run();
    let _ = fs::remove_file(&path);
    res
}

fn guessed_image_ext(bytes: &[u8]) -> &'static str {
    match image::guess_format(bytes).ok() {
        Some(image::ImageFormat::Png) => "png",
        Some(image::ImageFormat::Jpeg) => "jpg",
        Some(image::ImageFormat::Gif) => "gif",
        Some(image::ImageFormat::Bmp) => "bmp",
        Some(image::ImageFormat::WebP) => "webp",
        _ => "img",
    }
}

fn temp_preview_path(ext: &str) -> std::path::PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let mut path = std::env::temp_dir();
    path.push(format!("ytuff-art-{stamp}.{ext}"));
    path
}

fn hot(v: &str) -> Span<'static> {
    Span::styled(v.to_string(), Style::default().fg(Color::White).bold())
}

fn pill(text: &str, color: Color) -> Span<'static> {
    Span::styled(
        format!(" {} ", text),
        Style::default().fg(Color::Black).bg(color),
    )
}

fn playback_state_label(is_playing: bool) -> (&'static str, Color) {
    if is_playing {
        ("PLAYING", Color::LightGreen)
    } else {
        ("PAUSED", Color::Yellow)
    }
}

fn is_playback_error(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "error",
        "failed",
        "could not",
        "unavailable",
        "not supported",
        "sign in to confirm",
        "no audio output",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

fn buffering_spinner(elapsed: Duration) -> &'static str {
    const FRAMES: [&str; 4] = ["|", "/", "-", "\\"];
    FRAMES[(elapsed.as_millis() / 200) as usize % FRAMES.len()]
}

fn buffering_elapsed_label(elapsed: Duration) -> String {
    format!("Starting playback · {}s elapsed", elapsed.as_secs())
}

fn clock(secs: u64) -> String {
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

fn clock_total(secs: u64) -> String {
    if secs == 0 {
        "--:--".to_string()
    } else {
        clock(secs)
    }
}

fn trim(v: &str, n: usize) -> String {
    if v.len() <= n {
        v.to_string()
    } else {
        let keep = n.saturating_sub(3);
        let cut = v
            .char_indices()
            .map(|(idx, _)| idx)
            .take_while(|idx| *idx <= keep)
            .last()
            .unwrap_or(0);
        format!("{}...", &v[..cut])
    }
}

fn bar(cur: u64, tot: u64, n: usize) -> String {
    let n = n.max(10);
    if tot == 0 {
        return "·".repeat(n);
    }
    let fill = ((cur as f64 / tot as f64).clamp(0.0, 1.0) * n as f64).round() as usize;
    let knob_at = fill.saturating_sub(1).min(n.saturating_sub(1));
    let mut out = String::with_capacity(n);
    for i in 0..n {
        if i == knob_at {
            out.push('●');
        } else if i < fill {
            out.push('█');
        } else {
            out.push('·');
        }
    }
    out
}

fn inner(r: Rect) -> Rect {
    Rect {
        x: r.x.saturating_add(1),
        y: r.y.saturating_add(1),
        width: r.width.saturating_sub(2),
        height: r.height.saturating_sub(2),
    }
}

fn centered(r: Rect, px: u16, py: u16) -> Rect {
    let v = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - py) / 2),
            Constraint::Percentage(py),
            Constraint::Percentage((100 - py) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - px) / 2),
            Constraint::Percentage(px),
            Constraint::Percentage((100 - px) / 2),
        ])
        .split(v[1])[1]
}

#[cfg(test)]
mod tests {
    use super::{
        buffering_elapsed_label, buffering_spinner, build_help_lines, draw_help, draw_list_box,
        is_playback_error, trim, App, Mode, NormalActionOutcome, ScSrv,
    };
    use crate::appdata::{Action, AppConfig, AppPaths, KeyBind, Keybindings};
    use crate::core::Core;
    use crate::playback::{PlaybackCommand, PlaybackHandle};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;

    fn test_app(keybindings: Keybindings) -> (App, mpsc::Receiver<PlaybackCommand>) {
        let (pb_tx, pb_rx) = mpsc::channel();
        let (_dev_tx, devices_rx) = mpsc::channel();
        let (_auto_tx, autoplay_rx) = mpsc::channel();
        let (_rep_tx, repeat_rx) = mpsc::channel();
        let (_shuf_tx, shuffle_rx) = mpsc::channel();
        let (_vol_tx, volume_rx) = mpsc::channel();
        let (_viz_tx, visualizer_rx) = mpsc::channel();
        let (_msg_tx, msg_rx) = mpsc::channel();
        let pb = PlaybackHandle {
            tx: pb_tx,
            position_rx: Arc::new(Mutex::new(None)),
            devices_rx,
            autoplay_rx,
            repeat_rx,
            shuffle_rx,
            volume_rx,
            visualizer_rx,
            msg_rx,
        };
        let (sc_tx, _sc_rx) = mpsc::channel();
        let (_sc_evt_tx, sc_evt_rx) = mpsc::channel();
        let sc = ScSrv {
            tx: sc_tx,
            rx: sc_evt_rx,
        };
        (App::new(Core::new(), pb, sc, true, keybindings), pb_rx)
    }

    #[test]
    fn trim_handles_unicode_boundaries() {
        let title = "Tere Mere Hothon Pe – Lyrical | तेरे मेरे होठों पे";
        let trimmed = trim(title, 54);
        assert!(trimmed.ends_with("..."));
        assert!(trimmed.is_char_boundary(trimmed.len()));
    }

    #[test]
    fn buffering_status_reports_elapsed_time() {
        assert_eq!(
            buffering_elapsed_label(Duration::from_millis(6_900)),
            "Starting playback · 6s elapsed"
        );
        assert_eq!(buffering_spinner(Duration::from_millis(0)), "|");
        assert_eq!(buffering_spinner(Duration::from_millis(200)), "/");
    }

    #[test]
    fn resolver_failures_are_recognized_as_playback_errors() {
        assert!(is_playback_error(
            "YouTube stream resolution failed. Sign in to confirm you're not a bot"
        ));
        assert!(is_playback_error("No audio output available"));
        assert!(!is_playback_error("Playback started"));
    }

    #[test]
    fn remapped_next_key_dispatches_next_and_ignores_old_key() {
        let mut overrides = BTreeMap::new();
        overrides.insert(Action::NextTrack, vec![KeyBind::parse("l").unwrap()]);
        overrides.insert(Action::YoutubeLogin, Vec::new());
        let keybindings = Keybindings::from_overrides(overrides).unwrap();

        let (mut app, pb_rx) = test_app(keybindings.clone());
        let mut base_cfg = AppConfig::default();
        base_cfg.keybindings = keybindings;
        let cfg = Arc::new(Mutex::new(base_cfg));
        let paths = AppPaths::discover();

        let outcome_n = app.dispatch_normal_key(&KeyEvent::from(KeyCode::Char('n')), &cfg, &paths);
        assert_eq!(outcome_n, NormalActionOutcome::Handled);
        assert!(
            pb_rx.try_recv().is_err(),
            "old key 'n' should do nothing once remapped"
        );

        let outcome_l = app.dispatch_normal_key(&KeyEvent::from(KeyCode::Char('l')), &cfg, &paths);
        assert_eq!(outcome_l, NormalActionOutcome::Handled);
        assert!(matches!(pb_rx.try_recv(), Ok(PlaybackCommand::Next)));
    }

    #[test]
    fn help_overlay_reflects_remapped_key() {
        let mut overrides = BTreeMap::new();
        overrides.insert(Action::NextTrack, vec![KeyBind::parse("l").unwrap()]);
        overrides.insert(Action::YoutubeLogin, vec![KeyBind::parse("w").unwrap()]);
        let keybindings = Keybindings::from_overrides(overrides).unwrap();

        for two_columns in [false, true] {
            let rendered = build_help_lines(&keybindings, two_columns)
                .into_iter()
                .map(|line| {
                    line.spans
                        .into_iter()
                        .map(|span| span.content.into_owned())
                        .collect::<String>()
                })
                .collect::<Vec<_>>();

            let next_line = rendered
                .iter()
                .find(|line| line.contains(Action::NextTrack.description()))
                .expect("help overlay should list NextTrack");
            assert!(
                next_line.contains("l ") && next_line.contains("Next track"),
                "expected remapped key 'l' in line: {next_line:?}"
            );
            assert!(
                !next_line.trim_start().starts_with("n "),
                "old key 'n' should not appear for NextTrack: {next_line:?}"
            );

            let login_line = rendered
                .iter()
                .find(|line| line.contains(Action::YoutubeLogin.description()))
                .expect("help overlay should list YoutubeLogin");
            assert!(
                login_line.contains("w "),
                "expected remapped key 'w' in login line: {login_line:?}"
            );
        }
    }

    fn render_buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    #[test]
    fn help_overlay_scrolls_to_bottom_at_narrow_widths() {
        for width in [60u16, 70, 76, 80] {
            let (mut app, _rx) = test_app(Keybindings::default());
            app.show_help = true;
            app.help_scroll = u16::MAX;

            let backend = ratatui::backend::TestBackend::new(width, 24);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal
                .draw(|f| draw_help(f, &mut app, f.area()))
                .unwrap();

            let text = render_buffer_text(terminal.backend().buffer());
            let box_rows = text
                .lines()
                .filter(|line| line.contains('│'))
                .map(|line| {
                    line.trim()
                        .trim_start_matches('│')
                        .trim_end_matches('│')
                        .trim()
                        .to_string()
                })
                .collect::<Vec<_>>();
            let joined = box_rows.join(" ");
            assert!(
                joined.contains("minimizes to tray"),
                "expected bottom help line to be visible when scrolled at {width} cols:\n{text}"
            );
            assert!(
                box_rows
                    .last()
                    .is_some_and(|last| last.contains("tray")),
                "expected last rendered row inside box to hold the final word at {width} cols (no overshoot or hidden rows):\n{text}"
            );
        }
    }

    #[test]
    fn help_scroll_clamps_stored_value_so_up_responds_immediately() {
        let (mut app, _rx) = test_app(Keybindings::default());
        app.show_help = true;

        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_help(f, &mut app, f.area()))
            .unwrap();
        let max_scroll = app.help_max_scroll;
        assert!(max_scroll > 0);

        for _ in 0..(max_scroll + 25) {
            app.handle_help_key(&KeyEvent::from(KeyCode::Down));
        }
        app.handle_help_key(&KeyEvent::from(KeyCode::PageDown));
        assert_eq!(app.help_scroll, max_scroll);

        app.handle_help_key(&KeyEvent::from(KeyCode::Up));
        assert_eq!(app.help_scroll, max_scroll - 1);
    }

    #[test]
    fn folders_overlay_does_not_clash_with_remapped_actions() {
        // 1. "download": "Ctrl+d" must not trigger 'd' (remove folder) in Folders overlay.
        let mut dl_value = serde_json::to_value(AppConfig::default()).unwrap();
        dl_value["keybindings"] = serde_json::json!({ "download": "Ctrl+d" });
        let dl_cfg = serde_json::from_value::<AppConfig>(dl_value).unwrap();
        let (mut app, _rx) = test_app(dl_cfg.keybindings);
        app.core
            .scan_paths
            .lock()
            .unwrap()
            .extend([PathBuf::from("/music/one"), PathBuf::from("/music/two")]);
        app.show_fld = true;
        app.fld_st.select(Some(0));

        let should_quit = app.handle_folders_key(&KeyEvent::new(
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
        ));
        assert!(!should_quit);
        assert_eq!(app.core.scan_paths.lock().unwrap().len(), 2);

        // 2. "quit": "d" must still let 'd' remove the selected folder instead of quitting.
        let mut quit_value = serde_json::to_value(AppConfig::default()).unwrap();
        quit_value["keybindings"] = serde_json::json!({ "quit": "d" });
        let quit_cfg = serde_json::from_value::<AppConfig>(quit_value).unwrap();
        let (mut app2, _rx2) = test_app(quit_cfg.keybindings);
        app2.core
            .scan_paths
            .lock()
            .unwrap()
            .extend([PathBuf::from("/music/one"), PathBuf::from("/music/two")]);
        app2.show_fld = true;
        app2.fld_st.select(Some(0));

        let should_quit =
            app2.handle_folders_key(&KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert!(!should_quit, "plain 'd' in Folders overlay should not quit");
        let remaining = app2.core.scan_paths.lock().unwrap().clone();
        assert_eq!(remaining, vec![PathBuf::from("/music/two")]);

        // 3. "add_to_queue": "Ctrl+a" must not trigger 'a' (search all folders).
        let mut add_value = serde_json::to_value(AppConfig::default()).unwrap();
        add_value["keybindings"] = serde_json::json!({ "add_to_queue": "Ctrl+a" });
        let add_cfg = serde_json::from_value::<AppConfig>(add_value).unwrap();
        let (mut app3, _rx3) = test_app(add_cfg.keybindings);
        app3.show_fld = true;
        let should_quit = app3.handle_folders_key(&KeyEvent::new(
            KeyCode::Char('a'),
            KeyModifiers::CONTROL,
        ));
        assert!(!should_quit);
        assert!(app3.show_fld);
        assert!(!app3.inp);

        // 4. "quit": "a" must still let 'a' trigger search all folders instead of quitting.
        let mut quit_a_value = serde_json::to_value(AppConfig::default()).unwrap();
        quit_a_value["keybindings"] = serde_json::json!({ "quit": "a" });
        let quit_a_cfg = serde_json::from_value::<AppConfig>(quit_a_value).unwrap();
        let (mut app4, _rx4) = test_app(quit_a_cfg.keybindings);
        app4.show_fld = true;
        let should_quit =
            app4.handle_folders_key(&KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(!should_quit, "plain 'a' in Folders overlay should not quit");
        assert!(!app4.show_fld);
        assert!(app4.inp);
    }

    #[test]
    fn startup_opens_help_with_all_config_warnings_at_80_columns() {
        let mut value = serde_json::to_value(AppConfig::default()).unwrap();
        value["keybindings"] = serde_json::json!({
            "next_track": "p",
            "cycle_repeat": "n"
        });
        let cfg = serde_json::from_value::<AppConfig>(value).unwrap();
        let (mut app, _rx) = test_app(cfg.keybindings);
        assert!(app.show_help);

        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_help(f, &mut app, f.area()))
            .unwrap();

        let text = render_buffer_text(terminal.backend().buffer());
        assert!(text.contains("Config Warnings"));
        assert!(text.contains("next_track"));
        assert!(text.contains("cycle_repeat"));
    }

    #[test]
    fn empty_list_hints_reflect_remapped_keys() {
        let mut value = serde_json::to_value(AppConfig::default()).unwrap();
        value["keybindings"] = serde_json::json!({
            "search": "f",
            "seek_forward_30": null,
            "youtube_home": "H",
            "youtube_login": "w"
        });
        let cfg = serde_json::from_value::<AppConfig>(value).unwrap();
        let (mut app, _rx) = test_app(cfg.keybindings);
        app.md = Mode::Sc;
        app.sc_info.user = false;

        let backend = ratatui::backend::TestBackend::new(100, 10);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_list_box(f, &mut app, f.area()))
            .unwrap();

        let text = render_buffer_text(terminal.backend().buffer());
        assert!(
            text.contains("Press H for Home, f to search, or sign in with w"),
            "expected remapped keys in empty-list hint:\n{text}"
        );
    }

    #[test]
    fn folders_overlay_takes_plain_d_and_a_before_minimize_to_tray() {
        // 1. With minimize_to_tray = "d", plain 'd' inside Folders removes the folder
        //    instead of minimizing, Ctrl+d does neither, and 'd' outside Folders minimizes.
        let mut value = serde_json::to_value(AppConfig::default()).unwrap();
        value["keybindings"] = serde_json::json!({
            "audio_devices": null,
            "minimize_to_tray": "d"
        });
        let cfg_parsed = serde_json::from_value::<AppConfig>(value).unwrap();
        assert!(cfg_parsed.keybindings.warnings().is_empty());
        let (mut app, _rx) = test_app(cfg_parsed.keybindings.clone());
        let cfg = Arc::new(Mutex::new(cfg_parsed));
        let paths = AppPaths::discover();
        app.core
            .scan_paths
            .lock()
            .unwrap()
            .extend([PathBuf::from("/music/one"), PathBuf::from("/music/two")]);
        app.show_fld = true;
        app.fld_st.select(Some(0));

        let ctrl_d = app.dispatch_key_press(
            &KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &cfg,
            &paths,
        );
        assert_eq!(ctrl_d, NormalActionOutcome::Handled);
        assert_eq!(app.core.scan_paths.lock().unwrap().len(), 2);

        let plain_d_in_folders = app.dispatch_key_press(
            &KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &cfg,
            &paths,
        );
        assert_eq!(plain_d_in_folders, NormalActionOutcome::Handled);
        assert_eq!(
            *app.core.scan_paths.lock().unwrap(),
            vec![PathBuf::from("/music/two")]
        );

        app.show_fld = false;
        let plain_d_outside_folders = app.dispatch_key_press(
            &KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &cfg,
            &paths,
        );
        assert_eq!(plain_d_outside_folders, NormalActionOutcome::MinimizeToTray);

        // 2. With minimize_to_tray = "a", plain 'a' inside Folders opens search-all
        //    instead of minimizing, Ctrl+a does neither, and 'a' outside Folders minimizes.
        let mut value_a = serde_json::to_value(AppConfig::default()).unwrap();
        value_a["keybindings"] = serde_json::json!({
            "add_to_queue": null,
            "minimize_to_tray": "a"
        });
        let cfg_a_parsed = serde_json::from_value::<AppConfig>(value_a).unwrap();
        assert!(cfg_a_parsed.keybindings.warnings().is_empty());
        let (mut app2, _rx2) = test_app(cfg_a_parsed.keybindings.clone());
        let cfg_a = Arc::new(Mutex::new(cfg_a_parsed));
        app2.show_fld = true;

        let ctrl_a = app2.dispatch_key_press(
            &KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            &cfg_a,
            &paths,
        );
        assert_eq!(ctrl_a, NormalActionOutcome::Handled);
        assert!(app2.show_fld);
        assert!(!app2.inp);

        let plain_a_in_folders = app2.dispatch_key_press(
            &KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            &cfg_a,
            &paths,
        );
        assert_eq!(plain_a_in_folders, NormalActionOutcome::Handled);
        assert!(!app2.show_fld);
        assert!(app2.inp);

        app2.inp = false;
        let plain_a_outside_folders = app2.dispatch_key_press(
            &KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            &cfg_a,
            &paths,
        );
        assert_eq!(plain_a_outside_folders, NormalActionOutcome::MinimizeToTray);

        // 3. With minimize_to_tray = "Ctrl+d", Ctrl+d inside Folders still minimizes
        //    while plain 'd' still removes the selected folder.
        let mut value_ctrl_d = serde_json::to_value(AppConfig::default()).unwrap();
        value_ctrl_d["keybindings"] = serde_json::json!({
            "minimize_to_tray": "Ctrl+d"
        });
        let cfg_ctrl_d_parsed = serde_json::from_value::<AppConfig>(value_ctrl_d).unwrap();
        assert!(cfg_ctrl_d_parsed.keybindings.warnings().is_empty());
        let (mut app3, _rx3) = test_app(cfg_ctrl_d_parsed.keybindings.clone());
        let cfg_ctrl_d = Arc::new(Mutex::new(cfg_ctrl_d_parsed));
        app3.core
            .scan_paths
            .lock()
            .unwrap()
            .extend([PathBuf::from("/music/one"), PathBuf::from("/music/two")]);
        app3.show_fld = true;
        app3.fld_st.select(Some(0));

        let plain_d = app3.dispatch_key_press(
            &KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &cfg_ctrl_d,
            &paths,
        );
        assert_eq!(plain_d, NormalActionOutcome::Handled);
        assert_eq!(
            *app3.core.scan_paths.lock().unwrap(),
            vec![PathBuf::from("/music/two")]
        );

        let ctrl_d_tray = app3.dispatch_key_press(
            &KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &cfg_ctrl_d,
            &paths,
        );
        assert_eq!(ctrl_d_tray, NormalActionOutcome::MinimizeToTray);
    }
}
