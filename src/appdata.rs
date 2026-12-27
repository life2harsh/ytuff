use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::de::{self, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
#[cfg(target_os = "windows")]
use std::path::Path;
use std::path::PathBuf;

#[cfg(target_os = "windows")]
use aes_gcm::aead::{generic_array::GenericArray, Aead, KeyInit};
#[cfg(target_os = "windows")]
use aes_gcm::{Aes256Gcm, Nonce};
#[cfg(target_os = "windows")]
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
#[cfg(target_os = "windows")]
use std::ffi::OsString;
#[cfg(target_os = "windows")]
use std::os::windows::ffi::OsStringExt;
#[cfg(target_os = "windows")]
use std::process::Command;
#[cfg(target_os = "windows")]
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, BOOL, HANDLE};
#[cfg(target_os = "windows")]
use windows_sys::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};
#[cfg(target_os = "windows")]
use windows_sys::Win32::Security::{
    DuplicateToken, ImpersonateLoggedOnUser, RevertToSelf, SecurityImpersonation, TOKEN_DUPLICATE,
    TOKEN_QUERY,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::ProcessStatus::{EnumProcesses, K32GetProcessImageFileNameW};
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
};

const APP_DIR_NAME: &str = "ytuff";
const LEGACY_APP_DIR_NAME: &str = "rustplayer";

#[derive(Clone, Debug)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub config_file: PathBuf,
    pub playlists_file: PathBuf,
    pub lyrics_dir: PathBuf,
    pub downloads_dir: PathBuf,
}

impl AppPaths {
    pub fn discover() -> Self {
        let config_root = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        let data_root = dirs::data_local_dir().unwrap_or_else(|| config_root.clone());
        let cache_root = dirs::cache_dir().unwrap_or_else(|| data_root.clone());

        let config_dir = preferred_app_dir(config_root);
        let data_dir = preferred_app_dir(data_root);
        let cache_dir = preferred_app_dir(cache_root);

        let mut config_file = config_dir.clone();
        config_file.push("config.json");

        let mut playlists_file = data_dir.clone();
        playlists_file.push("playlists.json");

        let mut lyrics_dir = cache_dir.clone();
        lyrics_dir.push("lyrics");

        let mut downloads_dir = data_dir.clone();
        downloads_dir.push("downloads");

        Self {
            config_dir,
            data_dir,
            cache_dir,
            config_file,
            playlists_file,
            lyrics_dir,
            downloads_dir,
        }
    }

    pub fn ensure(&self) -> Result<()> {
        for dir in [
            &self.config_dir,
            &self.data_dir,
            &self.cache_dir,
            &self.lyrics_dir,
            &self.downloads_dir,
        ] {
            fs::create_dir_all(dir)
                .with_context(|| format!("Could not create {}", dir.display()))?;
        }
        Ok(())
    }
}

fn preferred_app_dir(base: PathBuf) -> PathBuf {
    let dir = base.join(APP_DIR_NAME);
    if dir.exists() {
        return dir;
    }

    let legacy_dir = base.join(LEGACY_APP_DIR_NAME);
    if legacy_dir.exists() {
        return legacy_dir;
    }

    dir
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    SwitchMode,
    Search,
    PlayOrOpen,
    AddToQueue,
    LikeTrack,
    ClearQueue,
    PlayCollection,
    QueueCollection,
    TogglePause,
    Resume,
    NextTrack,
    PrevTrack,
    CycleRepeat,
    ToggleShuffle,
    #[serde(rename = "seek_backward_5")]
    SeekBackward5,
    #[serde(rename = "seek_forward_5")]
    SeekForward5,
    #[serde(rename = "seek_backward_30")]
    SeekBackward30,
    #[serde(rename = "seek_forward_30")]
    SeekForward30,
    OpenLink,
    PreviewArt,
    Lyrics,
    Download,
    YoutubeHome,
    AccountPlaylists,
    GoBack,
    ToggleAutoplay,
    YoutubeLogin,
    YoutubeLogout,
    VolumeUp,
    VolumeDown,
    Mute,
    AudioDevices,
    LocalFolders,
    Visualizer,
    ToggleBufferingStatus,
    MoveDown,
    MoveUp,
    QueueDown,
    QueueUp,
    MinimizeToTray,
    Help,
    Quit,
}

impl Action {
    pub const ALL: &'static [Action] = &[
        Action::SwitchMode,
        Action::Search,
        Action::PlayOrOpen,
        Action::AddToQueue,
        Action::LikeTrack,
        Action::ClearQueue,
        Action::PlayCollection,
        Action::QueueCollection,
        Action::TogglePause,
        Action::Resume,
        Action::NextTrack,
        Action::PrevTrack,
        Action::CycleRepeat,
        Action::ToggleShuffle,
        Action::SeekBackward5,
        Action::SeekForward5,
        Action::SeekBackward30,
        Action::SeekForward30,
        Action::OpenLink,
        Action::PreviewArt,
        Action::Lyrics,
        Action::Download,
        Action::YoutubeHome,
        Action::AccountPlaylists,
        Action::GoBack,
        Action::ToggleAutoplay,
        Action::YoutubeLogin,
        Action::YoutubeLogout,
        Action::VolumeUp,
        Action::VolumeDown,
        Action::Mute,
        Action::AudioDevices,
        Action::LocalFolders,
        Action::Visualizer,
        Action::ToggleBufferingStatus,
        Action::MoveDown,
        Action::MoveUp,
        Action::QueueDown,
        Action::QueueUp,
        Action::MinimizeToTray,
        Action::Help,
        Action::Quit,
    ];

    pub const fn config_name(self) -> &'static str {
        match self {
            Action::SwitchMode => "switch_mode",
            Action::Search => "search",
            Action::PlayOrOpen => "play_or_open",
            Action::AddToQueue => "add_to_queue",
            Action::LikeTrack => "like_track",
            Action::ClearQueue => "clear_queue",
            Action::PlayCollection => "play_collection",
            Action::QueueCollection => "queue_collection",
            Action::TogglePause => "toggle_pause",
            Action::Resume => "resume",
            Action::NextTrack => "next_track",
            Action::PrevTrack => "prev_track",
            Action::CycleRepeat => "cycle_repeat",
            Action::ToggleShuffle => "toggle_shuffle",
            Action::SeekBackward5 => "seek_backward_5",
            Action::SeekForward5 => "seek_forward_5",
            Action::SeekBackward30 => "seek_backward_30",
            Action::SeekForward30 => "seek_forward_30",
            Action::OpenLink => "open_link",
            Action::PreviewArt => "preview_art",
            Action::Lyrics => "lyrics",
            Action::Download => "download",
            Action::YoutubeHome => "youtube_home",
            Action::AccountPlaylists => "account_playlists",
            Action::GoBack => "go_back",
            Action::ToggleAutoplay => "toggle_autoplay",
            Action::YoutubeLogin => "youtube_login",
            Action::YoutubeLogout => "youtube_logout",
            Action::VolumeUp => "volume_up",
            Action::VolumeDown => "volume_down",
            Action::Mute => "mute",
            Action::AudioDevices => "audio_devices",
            Action::LocalFolders => "local_folders",
            Action::Visualizer => "visualizer",
            Action::ToggleBufferingStatus => "toggle_buffering_status",
            Action::MoveDown => "move_down",
            Action::MoveUp => "move_up",
            Action::QueueDown => "queue_down",
            Action::QueueUp => "queue_up",
            Action::MinimizeToTray => "minimize_to_tray",
            Action::Help => "help",
            Action::Quit => "quit",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Action::SwitchMode => "Switch local / YouTube mode",
            Action::Search => "Search current mode",
            Action::PlayOrOpen => "Play track / open collection",
            Action::AddToQueue => "Add selected track to queue",
            Action::LikeTrack => "Like current/selected track",
            Action::ClearQueue => "Clear queue",
            Action::PlayCollection => "Play selected playlist/album",
            Action::QueueCollection => "Queue selected playlist/album",
            Action::TogglePause => "Pause / resume playback",
            Action::Resume => "Resume playback",
            Action::NextTrack => "Next track",
            Action::PrevTrack => "Previous track",
            Action::CycleRepeat => "Cycle repeat off / all / one",
            Action::ToggleShuffle => "Toggle shuffle",
            Action::SeekBackward5 => "Seek backward 5s",
            Action::SeekForward5 => "Seek forward 5s",
            Action::SeekBackward30 => "Seek backward 30s",
            Action::SeekForward30 => "Seek forward 30s",
            Action::OpenLink => "Open selected YouTube link",
            Action::PreviewArt => "Preview artwork with wimg",
            Action::Lyrics => "Open lyrics",
            Action::Download => "Download track/playlist/album",
            Action::YoutubeHome => "Load YouTube home",
            Action::AccountPlaylists => "Load account playlists",
            Action::GoBack => "Go back",
            Action::ToggleAutoplay => "Toggle autoplay",
            Action::YoutubeLogin => "Open YouTube login window",
            Action::YoutubeLogout => "Sign out of YouTube",
            Action::VolumeUp => "Volume up",
            Action::VolumeDown => "Volume down",
            Action::Mute => "Mute / unmute",
            Action::AudioDevices => "Audio devices",
            Action::LocalFolders => "Local folders",
            Action::Visualizer => "Toggle visualizer",
            Action::ToggleBufferingStatus => "Toggle buffering indicator",
            Action::MoveDown => "Move selection down",
            Action::MoveUp => "Move selection up",
            Action::QueueDown => "Move queue selection down",
            Action::QueueUp => "Move queue selection up",
            Action::MinimizeToTray => "Minimize to tray",
            Action::Help => "Open / close help",
            Action::Quit => "Quit or close overlay",
        }
    }

    pub const fn default_keys(self) -> &'static [&'static str] {
        match self {
            Action::SwitchMode => &["s"],
            Action::Search => &["/"],
            Action::PlayOrOpen => &["Enter"],
            Action::AddToQueue => &["a"],
            Action::LikeTrack => &["S"],
            Action::ClearQueue => &["c"],
            Action::PlayCollection => &["P"],
            Action::QueueCollection => &["Q"],
            Action::TogglePause => &["Space"],
            Action::Resume => &["r"],
            Action::NextTrack => &["n"],
            Action::PrevTrack => &["p"],
            Action::CycleRepeat => &["R"],
            Action::ToggleShuffle => &["z"],
            Action::SeekBackward5 => &["Left"],
            Action::SeekForward5 => &["Right"],
            Action::SeekBackward30 => &["b"],
            Action::SeekForward30 => &["f"],
            Action::OpenLink => &["o"],
            Action::PreviewArt => &["i"],
            Action::Lyrics => &["y"],
            Action::Download => &["D"],
            Action::YoutubeHome => &["g"],
            Action::AccountPlaylists => &["m"],
            Action::GoBack => &["u", "Backspace"],
            Action::ToggleAutoplay => &["A"],
            Action::YoutubeLogin => &["l"],
            Action::YoutubeLogout => &["L"],
            Action::VolumeUp => &["+", "="],
            Action::VolumeDown => &["-"],
            Action::Mute => &["0"],
            Action::AudioDevices => &["d"],
            Action::LocalFolders => &["F"],
            Action::Visualizer => &["v"],
            Action::ToggleBufferingStatus => &["B"],
            Action::MoveDown => &["j", "Down"],
            Action::MoveUp => &["k", "Up"],
            Action::QueueDown => &["J"],
            Action::QueueUp => &["K"],
            Action::MinimizeToTray => &["M"],
            Action::Help => &["?", "h"],
            Action::Quit => &["q"],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyBind {
    pub code: KeyCode,
    pub ctrl: bool,
    pub alt: bool,
}

impl KeyBind {
    pub const fn plain(code: KeyCode) -> Self {
        Self {
            code,
            ctrl: false,
            alt: false,
        }
    }

    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        if raw == " " {
            return Ok(Self::plain(KeyCode::Char(' ')));
        }

        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("key binding cannot be empty".to_string());
        }

        let mut rest = trimmed;
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;

        loop {
            let lower = rest.to_ascii_lowercase();
            if lower.starts_with("ctrl+") && rest.len() > 5 {
                ctrl = true;
                rest = &rest[5..];
            } else if lower.starts_with("control+") && rest.len() > 8 {
                ctrl = true;
                rest = &rest[8..];
            } else if lower.starts_with("alt+") && rest.len() > 4 {
                alt = true;
                rest = &rest[4..];
            } else if lower.starts_with("shift+") && rest.len() > 6 {
                shift = true;
                rest = &rest[6..];
            } else {
                break;
            }
        }

        let mut chars = rest.chars();
        let code = if let (Some(mut ch), None) = (chars.next(), chars.next()) {
            if ch.is_control() {
                return Err(format!("control character is not a valid key binding: '{raw}'"));
            }
            if shift && (ctrl || alt || !ch.is_ascii_alphabetic()) {
                return Err(format!(
                    "Shift+ modifier cannot be used in '{raw}'; bind the character directly or omit Shift+"
                ));
            }
            if shift && ch.is_ascii_alphabetic() {
                ch = ch.to_ascii_uppercase();
            } else if (ctrl || alt) && ch.is_ascii_alphabetic() {
                ch = ch.to_ascii_lowercase();
            }
            if ctrl && !ch.is_ascii_alphabetic() {
                return Err(format!(
                    "'{raw}' does not work reliably in most terminals; use 'Ctrl+<letter>' or omit Ctrl+"
                ));
            }
            if ctrl && !alt && matches!(ch, 'm' | 'i') {
                let equivalent = if ch == 'm' { "Enter" } else { "Tab" };
                return Err(format!(
                    "'{raw}' is sent as {equivalent} by most terminals; bind '{equivalent}' instead"
                ));
            }
            KeyCode::Char(ch)
        } else {
            if shift && (ctrl || alt || !rest.eq_ignore_ascii_case("tab")) {
                return Err(format!(
                    "Shift+ modifier is not supported for '{raw}'"
                ));
            }
            let code = match rest.to_ascii_lowercase().as_str() {
                "space" => KeyCode::Char(' '),
                "enter" | "return" => KeyCode::Enter,
                "esc" | "escape" => KeyCode::Esc,
                "backspace" | "bs" => KeyCode::Backspace,
                "tab" => {
                    if shift {
                        KeyCode::BackTab
                    } else {
                        KeyCode::Tab
                    }
                }
                "backtab" => KeyCode::BackTab,
                "up" => KeyCode::Up,
                "down" => KeyCode::Down,
                "left" => KeyCode::Left,
                "right" => KeyCode::Right,
                "home" => KeyCode::Home,
                "end" => KeyCode::End,
                "pageup" | "page_up" | "pgup" => KeyCode::PageUp,
                "pagedown" | "page_down" | "pgdown" => KeyCode::PageDown,
                "delete" | "del" => KeyCode::Delete,
                "insert" | "ins" => KeyCode::Insert,
                other => {
                    if let Some(num) = other.strip_prefix('f').and_then(|s| s.parse::<u8>().ok()) {
                        if (1..=12).contains(&num) {
                            KeyCode::F(num)
                        } else {
                            return Err(format!("unknown key binding '{raw}'"));
                        }
                    } else {
                        return Err(format!("unknown key binding '{raw}'"));
                    }
                }
            };
            if ctrl
                && matches!(
                    code,
                    KeyCode::Enter
                        | KeyCode::Esc
                        | KeyCode::Tab
                        | KeyCode::BackTab
                        | KeyCode::Backspace
                )
            {
                return Err(format!(
                    "'{raw}' does not work reliably in most terminals; omit Ctrl+ or use 'Ctrl+<letter>'"
                ));
            }
            code
        };

        Ok(Self { code, ctrl, alt })
    }

    pub fn matches(&self, key: &KeyEvent) -> bool {
        self.matches_with_altgr(key, true)
    }

    fn matches_exact(&self, key: &KeyEvent) -> bool {
        self.matches_with_altgr(key, false)
    }

    fn matches_with_altgr(&self, key: &KeyEvent, allow_altgr: bool) -> bool {
        let has_ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let has_alt = key.modifiers.contains(KeyModifiers::ALT);
        let altgr_char = allow_altgr
            && !self.ctrl
            && !self.alt
            && has_alt
            && matches!(key.code, KeyCode::Char(c) if !c.is_ascii_alphanumeric());
        if !altgr_char && (self.ctrl != has_ctrl || self.alt != has_alt) {
            return false;
        }
        match (self.code, key.code) {
            (KeyCode::Char(a), KeyCode::Char(b)) if self.ctrl || self.alt => {
                a.eq_ignore_ascii_case(&b)
            }
            _ => self.code == key.code,
        }
    }
}

impl fmt::Display for KeyBind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.alt {
            f.write_str("Alt+")?;
        }
        match self.code {
            KeyCode::Char(' ') => f.write_str("Space"),
            KeyCode::Char(c) => write!(f, "{c}"),
            KeyCode::Enter => f.write_str("Enter"),
            KeyCode::Esc => f.write_str("Esc"),
            KeyCode::Backspace => f.write_str("Backspace"),
            KeyCode::Tab => f.write_str("Tab"),
            KeyCode::BackTab => f.write_str("BackTab"),
            KeyCode::Up => f.write_str("Up"),
            KeyCode::Down => f.write_str("Down"),
            KeyCode::Left => f.write_str("Left"),
            KeyCode::Right => f.write_str("Right"),
            KeyCode::Home => f.write_str("Home"),
            KeyCode::End => f.write_str("End"),
            KeyCode::PageUp => f.write_str("PageUp"),
            KeyCode::PageDown => f.write_str("PageDown"),
            KeyCode::Delete => f.write_str("Delete"),
            KeyCode::Insert => f.write_str("Insert"),
            KeyCode::F(n) => write!(f, "F{n}"),
            other => write!(f, "{other:?}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct KeyBindingSpec(Vec<KeyBind>);

impl Serialize for KeyBindingSpec {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self.0.as_slice() {
            [single] => serializer.serialize_str(&single.to_string()),
            many => {
                let strings = many.iter().map(ToString::to_string).collect::<Vec<_>>();
                strings.serialize(serializer)
            }
        }
    }
}

impl<'de> Deserialize<'de> for KeyBindingSpec {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct KeyBindingVisitor;

        impl<'de> Visitor<'de> for KeyBindingVisitor {
            type Value = KeyBindingSpec;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a key string, an array of key strings, or null")
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(KeyBindingSpec(Vec::new()))
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(KeyBindingSpec(Vec::new()))
            }

            fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                KeyBind::parse(v)
                    .map(|kb| KeyBindingSpec(vec![kb]))
                    .map_err(de::Error::custom)
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: de::SeqAccess<'de>,
            {
                let mut keys = Vec::new();
                while let Some(raw) = seq.next_element::<String>()? {
                    let kb = KeyBind::parse(&raw).map_err(de::Error::custom)?;
                    if !keys.contains(&kb) {
                        keys.push(kb);
                    }
                }
                Ok(KeyBindingSpec(keys))
            }
        }

        deserializer.deserialize_any(KeyBindingVisitor)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keybindings {
    bindings: BTreeMap<Action, Vec<KeyBind>>,
    overrides: BTreeMap<Action, Vec<KeyBind>>,
    warnings: Vec<String>,
}

impl Default for Keybindings {
    fn default() -> Self {
        let mut bindings = BTreeMap::new();
        for &action in Action::ALL {
            let keys = action
                .default_keys()
                .iter()
                .map(|raw| {
                    KeyBind::parse(raw)
                        .unwrap_or_else(|err| panic!("invalid default key for {action:?}: {err}"))
                })
                .collect::<Vec<_>>();
            bindings.insert(action, keys);
        }
        Self {
            bindings,
            overrides: BTreeMap::new(),
            warnings: Vec::new(),
        }
    }
}

impl Keybindings {
    pub fn is_default(&self) -> bool {
        self.overrides.is_empty()
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    #[cfg(test)]
    pub fn from_overrides(
        overrides: BTreeMap<Action, Vec<KeyBind>>,
    ) -> std::result::Result<Self, String> {
        let mut keymap = Self::default();
        for (action, keys) in overrides {
            let mut deduped = Vec::new();
            for key in keys {
                if !deduped.contains(&key) {
                    deduped.push(key);
                }
            }
            keymap.bindings.insert(action, deduped.clone());
            keymap.overrides.insert(action, deduped);
        }
        keymap.validate()?;
        Ok(keymap)
    }

    fn from_overrides_lenient(
        raw_overrides: Vec<(Action, Vec<KeyBind>)>,
        mut warnings: Vec<String>,
    ) -> Self {
        let mut keymap = Self::default();
        let mut applied_overrides = BTreeMap::new();

        for (action, keys) in raw_overrides {
            let mut deduped = Vec::new();
            for key in keys {
                if !deduped.contains(&key) {
                    deduped.push(key);
                }
            }
            applied_overrides.insert(action, deduped);
        }

        // Resolve overrides iteratively so any rejected override's default keys
        // are put back into `seen` before remaining overrides are validated.
        loop {
            let mut seen: HashMap<KeyBind, Action> = HashMap::new();
            for &action in Action::ALL {
                if applied_overrides.contains_key(&action) {
                    continue;
                }
                if let Some(keys) = keymap.bindings.get(&action) {
                    for key in keys {
                        seen.insert(*key, action);
                    }
                }
            }

            let mut rejected = None;
            for (&action, keys) in &applied_overrides {
                for key in keys {
                    if let Some(&existing) = seen.get(key) {
                        rejected = Some((
                            action,
                            format!(
                                "keybinding conflict for '{}': '{}' is already assigned to '{}'; using default",
                                action.config_name(),
                                key,
                                existing.config_name()
                            ),
                        ));
                        break;
                    }
                }
                if rejected.is_some() {
                    break;
                }
                for key in keys {
                    seen.insert(*key, action);
                }
            }

            match rejected {
                Some((action, msg)) => {
                    warnings.push(msg);
                    applied_overrides.remove(&action);
                }
                None => break,
            }
        }

        for (action, keys) in applied_overrides {
            keymap.bindings.insert(action, keys.clone());
            keymap.overrides.insert(action, keys);
        }

        keymap.warnings = warnings;
        keymap
    }

    #[cfg(test)]
    pub fn validate(&self) -> std::result::Result<(), String> {
        let mut seen: HashMap<KeyBind, Action> = HashMap::new();
        for &action in Action::ALL {
            if let Some(keys) = self.bindings.get(&action) {
                for key in keys {
                    if let Some(existing) = seen.insert(*key, action) {
                        return Err(format!(
                            "keybinding conflict: '{}' is assigned to both '{}' and '{}'",
                            key,
                            existing.config_name(),
                            action.config_name()
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn keys(&self, action: Action) -> &[KeyBind] {
        self.bindings
            .get(&action)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn action_for_key(&self, key: &KeyEvent) -> Option<Action> {
        for &action in Action::ALL {
            if self.keys(action).iter().any(|kb| kb.matches_exact(key)) {
                return Some(action);
            }
        }
        for &action in Action::ALL {
            if self.keys(action).iter().any(|kb| kb.matches(key)) {
                return Some(action);
            }
        }
        None
    }

    pub fn label(&self, action: Action) -> String {
        let keys = self.keys(action);
        if keys.is_empty() {
            "unbound".to_string()
        } else {
            keys.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" / ")
        }
    }

    pub fn primary_label(&self, action: Action) -> String {
        self.keys(action)
            .first()
            .map(ToString::to_string)
            .unwrap_or_else(|| "-".to_string())
    }
}

impl Serialize for Keybindings {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut map = serializer.serialize_map(Some(self.overrides.len()))?;
        for (&action, keys) in &self.overrides {
            let spec = KeyBindingSpec(keys.clone());
            map.serialize_entry(action.config_name(), &spec)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Keybindings {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Null => Ok(Keybindings::default()),
            serde_json::Value::Object(map) => {
                let mut raw_overrides = Vec::new();
                let mut warnings = Vec::new();
                for (raw_action, raw_value) in map {
                    let Some(&action) = Action::ALL
                        .iter()
                        .find(|a| a.config_name() == raw_action)
                    else {
                        warnings.push(format!(
                            "unknown keybinding action '{raw_action}' ignored"
                        ));
                        continue;
                    };
                    match serde_json::from_value::<KeyBindingSpec>(raw_value) {
                        Ok(spec) => raw_overrides.push((action, spec.0)),
                        Err(err) => warnings.push(format!(
                            "invalid keybinding for '{raw_action}': {err}; using default"
                        )),
                    }
                }
                Ok(Keybindings::from_overrides_lenient(raw_overrides, warnings))
            }
            _ => {
                let mut kb = Keybindings::default();
                kb.warnings
                    .push("invalid 'keybindings' section; using defaults".to_string());
                Ok(kb)
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppConfig {
    pub quality: String,
    pub scan_paths: Vec<PathBuf>,
    pub autoplay: bool,
    pub lyrics_enabled: bool,
    pub auto_fetch_lyrics: bool,
    pub downloads_dir: Option<PathBuf>,
    pub youtube_cookie_header: Option<String>,
    pub youtube_cookie_file: Option<PathBuf>,
    pub youtube_auth_user: Option<String>,
    pub start_background_on_boot: bool,
    #[serde(default = "default_true")]
    pub show_buffering_status: bool,
    #[serde(default, skip_serializing_if = "Keybindings::is_default")]
    pub keybindings: Keybindings,
    #[serde(skip)]
    loaded_keybindings: Option<Keybindings>,
}

fn default_true() -> bool {
    true
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            quality: "high".to_string(),
            scan_paths: Vec::new(),
            autoplay: false,
            lyrics_enabled: true,
            auto_fetch_lyrics: true,
            downloads_dir: None,
            youtube_cookie_header: None,
            youtube_cookie_file: None,
            youtube_auth_user: None,
            start_background_on_boot: false,
            show_buffering_status: true,
            keybindings: Keybindings::default(),
            loaded_keybindings: None,
        }
    }
}

impl AppConfig {
    pub fn load(paths: &AppPaths) -> Result<Self> {
        paths.ensure()?;
        if !paths.config_file.exists() {
            let mut cfg = Self::default();
            cfg.save(paths)?;
            cfg.loaded_keybindings = Some(cfg.keybindings.clone());
            return Ok(cfg);
        }
        let txt = fs::read_to_string(&paths.config_file)
            .with_context(|| format!("Could not read {}", paths.config_file.display()))?;
        let mut cfg: Self = serde_json::from_str(&txt)
            .with_context(|| format!("Could not parse {}", paths.config_file.display()))?;
        cfg.loaded_keybindings = Some(cfg.keybindings.clone());
        Ok(cfg)
    }

    pub fn save(&self, paths: &AppPaths) -> Result<()> {
        paths.ensure()?;
        let mut out = serde_json::to_value(self)?;
        match fs::read_to_string(&paths.config_file) {
            Ok(disk_txt) => {
                let serde_json::Value::Object(disk_map) =
                    serde_json::from_str::<serde_json::Value>(&disk_txt).with_context(|| {
                        format!("Could not parse {}", paths.config_file.display())
                    })?
                else {
                    anyhow::bail!(
                        "Could not parse {}: expected a JSON object",
                        paths.config_file.display()
                    );
                };
                if self.loaded_keybindings.as_ref() == Some(&self.keybindings) {
                    if let Some(out_map) = out.as_object_mut() {
                        if let Some(disk_kb) = disk_map.get("keybindings") {
                            out_map.insert("keybindings".to_string(), disk_kb.clone());
                        } else {
                            out_map.remove("keybindings");
                        }
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("Could not read {}", paths.config_file.display()));
            }
        }
        let bytes = serde_json::to_vec_pretty(&out)?;
        fs::write(&paths.config_file, bytes)
            .with_context(|| format!("Could not write {}", paths.config_file.display()))
    }

    pub fn effective_downloads_dir(&self, paths: &AppPaths) -> PathBuf {
        self.downloads_dir
            .clone()
            .unwrap_or_else(|| paths.downloads_dir.clone())
    }

    pub fn cookie_header(&self) -> Result<Option<String>> {
        if let Some(header) = self
            .youtube_cookie_header
            .as_ref()
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            return Ok(Some(header.to_string()));
        }

        let Some(path) = self.youtube_cookie_file.as_ref() else {
            return Ok(browser_cookie_header());
        };
        let txt = fs::read_to_string(path)
            .with_context(|| format!("Could not read cookie source {}", path.display()))?;
        if let Some(header) = parse_cookie_source(&txt) {
            return Ok(Some(header));
        }

        Ok(browser_cookie_header())
    }
}

fn parse_cookie_source(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.contains('\t') {
        let pairs = trimmed
            .lines()
            .filter(|line| {
                let line = line.trim();
                !line.is_empty() && !line.starts_with('#')
            })
            .filter_map(|line| {
                let cols = line.split('\t').collect::<Vec<_>>();
                if cols.len() >= 7 {
                    Some(format!("{}={}", cols[5], cols[6]))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        if !pairs.is_empty() {
            return Some(pairs.join("; "));
        }
    }

    trimmed.contains('=').then(|| trimmed.to_string())
}

#[cfg(target_os = "windows")]
fn browser_cookie_header() -> Option<String> {
    let local = dirs::data_local_dir()?;
    let browsers = [
        local.join("Microsoft").join("Edge").join("User Data"),
        local.join("Google").join("Chrome").join("User Data"),
        local
            .join("BraveSoftware")
            .join("Brave-Browser")
            .join("User Data"),
    ];

    for root in browsers {
        if let Some(header) = chromium_cookie_header(&root) {
            return Some(header);
        }
    }

    None
}

#[cfg(not(target_os = "windows"))]
fn browser_cookie_header() -> Option<String> {
    None
}

#[cfg(target_os = "windows")]
#[derive(Deserialize)]
struct ChromiumCookieRow {
    domain: String,
    name: String,
    plain_value: String,
    encrypted_value_b64: String,
}

#[cfg(target_os = "windows")]
struct ChromiumKeys {
    legacy: Vec<u8>,
    app_bound: Vec<Vec<u8>>,
}

#[cfg(target_os = "windows")]
unsafe extern "system" {
    fn RtlAdjustPrivilege(
        privilege: i32,
        enable: BOOL,
        current_thread: BOOL,
        previous_value: *mut BOOL,
    ) -> i32;
}

#[cfg(target_os = "windows")]
fn chromium_cookie_header(root: &Path) -> Option<String> {
    let keys = chromium_keys(&root.join("Local State"))?;

    for profile in chromium_profiles(root) {
        let db_path = profile.join("Network").join("Cookies");
        let db_path = if db_path.exists() {
            db_path
        } else {
            profile.join("Cookies")
        };
        if !db_path.exists() {
            continue;
        }

        let rows = query_chromium_cookies(&db_path)?;
        if let Some(header) = cookie_header_from_browser(&keys, rows) {
            return Some(header);
        }
    }

    None
}

#[cfg(target_os = "windows")]
fn chromium_profiles(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();

    for name in ["Default", "Profile 1", "Profile 2", "Profile 3"] {
        let path = root.join(name);
        if path.is_dir() {
            out.push(path);
        }
    }

    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
                continue;
            };
            if path.is_dir()
                && (name == "Default" || name.starts_with("Profile "))
                && !out.iter().any(|existing| existing == &path)
            {
                out.push(path);
            }
        }
    }

    out
}

#[cfg(target_os = "windows")]
fn chromium_keys(local_state: &Path) -> Option<ChromiumKeys> {
    let txt = fs::read_to_string(local_state).ok()?;
    let json: serde_json::Value = serde_json::from_str(&txt).ok()?;
    let encoded = json.pointer("/os_crypt/encrypted_key")?.as_str()?;
    let mut encrypted = BASE64.decode(encoded).ok()?;
    if encrypted.starts_with(b"DPAPI") {
        encrypted.drain(..5);
    }
    let legacy = crypt_unprotect(&encrypted)?;
    let app_bound = json
        .pointer("/os_crypt/app_bound_encrypted_key")
        .and_then(serde_json::Value::as_str)
        .and_then(chromium_app_bound_keys)
        .unwrap_or_default();

    Some(ChromiumKeys { legacy, app_bound })
}

#[cfg(target_os = "windows")]
fn chromium_app_bound_keys(encoded: &str) -> Option<Vec<Vec<u8>>> {
    let raw = BASE64.decode(encoded).ok()?;
    if !raw.starts_with(b"APPB") {
        return None;
    }

    let system_decrypted = crypt_unprotect_as_system(&raw[4..])?;
    let user_decrypted = crypt_unprotect(&system_decrypted)?;
    if user_decrypted.len() < 61 {
        return None;
    }

    let decrypted_key = &user_decrypted[user_decrypted.len() - 61..];
    let mut keys = vec![decrypted_key[decrypted_key.len() - 32..].to_vec()];

    let aes_key = BASE64
        .decode("sxxuJBrIRnKNqcH6xJNmUc/7lE0UOrgWJ2vMbaAoR4c=")
        .ok()?;
    let iv = &decrypted_key[1..13];
    let mut ciphertext = decrypted_key[13..45].to_vec();
    ciphertext.extend_from_slice(&decrypted_key[45..]);
    let cipher = Aes256Gcm::new_from_slice(&aes_key).ok()?;
    let plain = cipher
        .decrypt(GenericArray::from_slice(iv), ciphertext.as_slice())
        .ok()?;
    keys.push(plain);
    Some(keys)
}

#[cfg(target_os = "windows")]
fn query_chromium_cookies(db_path: &Path) -> Option<Vec<ChromiumCookieRow>> {
    let script = r#"
import base64, json, os, shutil, sqlite3, sys, tempfile
src = sys.argv[1]
with tempfile.TemporaryDirectory(prefix="ytuff-cookies-") as tmp:
    dst = os.path.join(tmp, "Cookies")
    shutil.copy2(src, dst)
    for suffix in ("-wal", "-shm"):
        side = src + suffix
        if os.path.exists(side):
            shutil.copy2(side, dst + suffix)
    conn = sqlite3.connect(dst)
    cur = conn.cursor()
    cur.execute(
        "SELECT host_key, name, value, encrypted_value FROM cookies WHERE host_key LIKE ? OR host_key LIKE ? ORDER BY LENGTH(host_key) DESC",
        ("%youtube.com", "%music.youtube.com"),
    )
    rows = [
        {
            "domain": host_key or "",
            "name": name or "",
            "plain_value": value or "",
            "encrypted_value_b64": base64.b64encode(encrypted_value or b"").decode("ascii"),
        }
        for host_key, name, value, encrypted_value in cur.fetchall()
    ]
    print(json.dumps(rows))
"#;

    for (program, extra_args) in [("python", &[][..]), ("py", &["-3"][..])] {
        let mut cmd = Command::new(program);
        cmd.args(extra_args).arg("-c").arg(script).arg(db_path);
        let Ok(output) = cmd.output() else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let rows = serde_json::from_slice::<Vec<ChromiumCookieRow>>(&output.stdout).ok()?;
        if !rows.is_empty() {
            return Some(rows);
        }
    }

    None
}

#[cfg(target_os = "windows")]
fn cookie_header_from_browser(
    keys: &ChromiumKeys,
    cookies: Vec<ChromiumCookieRow>,
) -> Option<String> {
    let mut best = BTreeMap::<String, (u8, String)>::new();

    for cookie in cookies {
        let name = cookie.name.trim();
        if name.is_empty() {
            continue;
        }
        let Some(value) = chromium_cookie_value(keys, &cookie) else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }

        let rank = browser_cookie_rank(&cookie.domain);
        match best.get(name) {
            Some((current_rank, _)) if *current_rank > rank => continue,
            _ => {
                best.insert(name.to_string(), (rank, value.to_string()));
            }
        }
    }

    let header = best
        .into_iter()
        .map(|(name, (_, value))| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ");

    if header.is_empty() {
        None
    } else {
        Some(header)
    }
}

#[cfg(target_os = "windows")]
fn chromium_cookie_value(keys: &ChromiumKeys, cookie: &ChromiumCookieRow) -> Option<String> {
    if !cookie.plain_value.trim().is_empty() {
        return Some(cookie.plain_value.clone());
    }

    let encrypted = BASE64.decode(&cookie.encrypted_value_b64).ok()?;
    if encrypted.starts_with(b"v20") {
        let mut candidates = keys.app_bound.clone();
        candidates.push(keys.legacy.clone());
        return decrypt_chromium_gcm(&encrypted, &candidates, true);
    }
    if encrypted.starts_with(b"v10") || encrypted.starts_with(b"v11") {
        return decrypt_chromium_gcm(&encrypted, std::slice::from_ref(&keys.legacy), false);
    }

    let decrypted = crypt_unprotect(&encrypted)?;
    String::from_utf8(decrypted).ok()
}

#[cfg(target_os = "windows")]
fn decrypt_chromium_gcm(
    encrypted: &[u8],
    candidate_keys: &[Vec<u8>],
    strip_prefix: bool,
) -> Option<String> {
    if encrypted.len() <= 15 {
        return None;
    }

    let nonce = Nonce::from_slice(&encrypted[3..15]);
    let ciphertext = &encrypted[15..];
    for key in candidate_keys {
        let cipher = Aes256Gcm::new_from_slice(key).ok()?;
        let decrypted = match cipher.decrypt(nonce, ciphertext) {
            Ok(bytes) => bytes,
            Err(_) => continue,
        };
        let payload = if strip_prefix && decrypted.len() >= 32 {
            decrypted[32..].to_vec()
        } else {
            decrypted
        };
        if let Ok(text) = String::from_utf8(payload) {
            return Some(text);
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn crypt_unprotect_as_system(data: &[u8]) -> Option<Vec<u8>> {
    let token = start_system_impersonation()?;
    let decrypted = crypt_unprotect(data);
    stop_system_impersonation(token);
    decrypted
}

#[cfg(target_os = "windows")]
fn crypt_unprotect(data: &[u8]) -> Option<Vec<u8>> {
    let mut in_blob = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };

    unsafe {
        if CryptUnprotectData(
            &mut in_blob,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
            &mut out_blob,
        ) == 0
        {
            return None;
        }

        let bytes = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec();
        LocalFree(out_blob.pbData.cast());
        Some(bytes)
    }
}

#[cfg(target_os = "windows")]
fn start_system_impersonation() -> Option<HANDLE> {
    if !enable_debug_privilege() {
        return None;
    }
    let pid = system_process_pid()?;
    let process = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }

    let mut token = std::ptr::null_mut();
    let opened = unsafe { OpenProcessToken(process, TOKEN_DUPLICATE | TOKEN_QUERY, &mut token) };
    unsafe {
        CloseHandle(process);
    }
    if opened == 0 || token.is_null() {
        return None;
    }

    let mut duplicate = std::ptr::null_mut();
    let duplicated = unsafe { DuplicateToken(token, SecurityImpersonation, &mut duplicate) };
    unsafe {
        CloseHandle(token);
    }
    if duplicated == 0 || duplicate.is_null() {
        return None;
    }

    if unsafe { ImpersonateLoggedOnUser(duplicate) } == 0 {
        unsafe {
            CloseHandle(duplicate);
        }
        return None;
    }

    Some(duplicate)
}

#[cfg(target_os = "windows")]
fn stop_system_impersonation(token: HANDLE) {
    unsafe {
        CloseHandle(token);
        RevertToSelf();
    }
}

#[cfg(target_os = "windows")]
fn enable_debug_privilege() -> bool {
    let mut previous = 0;
    unsafe { RtlAdjustPrivilege(20, 1, 0, &mut previous) == 0 }
}

#[cfg(target_os = "windows")]
fn system_process_pid() -> Option<u32> {
    let mut needed = 0u32;
    let mut pids = vec![0u32; 1024];
    if unsafe { EnumProcesses(pids.as_mut_ptr(), (pids.len() * 4) as u32, &mut needed) } == 0 {
        return None;
    }
    pids.truncate((needed / 4) as usize);

    let mut fallback = None;
    for pid in pids {
        let Some(name) = process_name(pid) else {
            continue;
        };
        if name.eq_ignore_ascii_case("lsass.exe") {
            return Some(pid);
        }
        if name.eq_ignore_ascii_case("winlogon.exe") {
            fallback = Some(pid);
        }
    }
    fallback
}

#[cfg(target_os = "windows")]
fn process_name(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if handle.is_null() {
        return None;
    }

    let mut buffer = vec![0u16; 260];
    let len =
        unsafe { K32GetProcessImageFileNameW(handle, buffer.as_mut_ptr(), buffer.len() as u32) };
    unsafe {
        CloseHandle(handle);
    }
    if len == 0 {
        return None;
    }

    let path = OsString::from_wide(&buffer[..len as usize]);
    Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.to_string())
}

#[cfg(target_os = "windows")]
fn browser_cookie_rank(domain: &str) -> u8 {
    if domain.contains("music.youtube.com") {
        3
    } else if domain.ends_with(".youtube.com") {
        2
    } else if domain.contains("youtube.com") {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_netscape_cookie_file() {
        let raw = "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tVISITOR_INFO1_LIVE\tabc\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tdef\n";
        assert_eq!(
            parse_cookie_source(raw).as_deref(),
            Some("VISITOR_INFO1_LIVE=abc; SID=def")
        );
    }

    #[test]
    fn config_from_before_ipc_v2_still_loads() {
        let mut value = serde_json::to_value(AppConfig::default()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("daemon_addr".into(), "127.0.0.1:38185".into());

        let config: AppConfig = serde_json::from_value(value).unwrap();
        assert_eq!(config.quality, AppConfig::default().quality);
        let saved = serde_json::to_value(&config).unwrap();
        assert!(
            saved.get("daemon_addr").is_none(),
            "the old key is dropped on save"
        );
    }

    #[test]
    fn existing_config_defaults_buffering_status_to_visible() {
        let mut value = serde_json::to_value(AppConfig::default()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("show_buffering_status");

        let config: AppConfig = serde_json::from_value(value).unwrap();
        assert!(config.show_buffering_status);
    }

    #[test]
    fn existing_config_defaults_keybindings() {
        let mut value = serde_json::to_value(AppConfig::default()).unwrap();
        value.as_object_mut().unwrap().remove("keybindings");

        let config: AppConfig = serde_json::from_value(value).unwrap();
        assert_eq!(config.keybindings, Keybindings::default());
    }

    #[test]
    fn every_action_has_a_default_binding() {
        use std::collections::BTreeSet;

        let defaults = Keybindings::default();
        defaults
            .validate()
            .expect("default keybindings must not conflict");

        let mut seen = BTreeSet::new();
        for &action in Action::ALL {
            assert!(
                seen.insert(action),
                "duplicate action in Action::ALL: {action:?}"
            );
            assert!(
                !defaults.keys(action).is_empty(),
                "action {action:?} is missing a default key binding"
            );
            assert!(
                !action.description().is_empty(),
                "action {action:?} is missing a description"
            );
            assert_eq!(
                serde_json::to_value(action).unwrap(),
                serde_json::Value::String(action.config_name().to_string()),
                "config_name mismatch for {action:?}"
            );
        }
    }

    #[test]
    fn remapping_next_track_to_l_updates_lookup_and_clears_n() {
        let mut value = serde_json::to_value(AppConfig::default()).unwrap();
        value["keybindings"] = serde_json::json!({
            "next_track": "l",
            "youtube_login": null
        });

        let config: AppConfig = serde_json::from_value(value).unwrap();
        assert_eq!(
            config
                .keybindings
                .action_for_key(&KeyEvent::from(KeyCode::Char('l'))),
            Some(Action::NextTrack)
        );
        assert_eq!(
            config
                .keybindings
                .action_for_key(&KeyEvent::from(KeyCode::Char('n'))),
            None
        );
        assert_eq!(
            config
                .keybindings
                .action_for_key(&KeyEvent::from(KeyCode::Char('p'))),
            Some(Action::PrevTrack)
        );
    }

    #[test]
    fn duplicate_key_across_actions_is_rejected_with_clear_error() {
        let mut overrides = BTreeMap::new();
        overrides.insert(Action::NextTrack, vec![KeyBind::parse("l").unwrap()]);
        let err = Keybindings::from_overrides(overrides).unwrap_err();
        assert!(err.contains("conflict"), "unexpected error: {err}");
        assert!(err.contains("next_track"), "unexpected error: {err}");
        assert!(err.contains("youtube_login"), "unexpected error: {err}");

        let mut explicit = BTreeMap::new();
        explicit.insert(Action::NextTrack, vec![KeyBind::parse("x").unwrap()]);
        explicit.insert(Action::PrevTrack, vec![KeyBind::parse("x").unwrap()]);
        let err = Keybindings::from_overrides(explicit).unwrap_err();
        assert!(err.contains("conflict"), "unexpected error: {err}");
        assert!(err.contains("'x'"), "unexpected error: {err}");
        assert!(err.contains("next_track"), "unexpected error: {err}");
        assert!(err.contains("prev_track"), "unexpected error: {err}");
    }

    #[test]
    fn bad_or_outdated_keybindings_do_not_block_config_load() {
        let mut value = serde_json::to_value(AppConfig::default()).unwrap();
        value["keybindings"] = serde_json::json!({
            "removed_legacy_action": "x",
            "prev_track": "not_a_real_key",
            "next_track": "l",
            "volume_down": "_"
        });

        let cfg = serde_json::from_value::<AppConfig>(value).unwrap();
        assert!(!cfg.keybindings.warnings().is_empty());
        // Valid non-conflicting override still applies:
        assert_eq!(
            cfg.keybindings.keys(Action::VolumeDown),
            &[KeyBind::parse("_").unwrap()]
        );
        // Invalid / conflicting / unknown entries fall back to defaults:
        assert_eq!(
            cfg.keybindings.keys(Action::PrevTrack),
            &[KeyBind::parse("p").unwrap()]
        );
        assert_eq!(
            cfg.keybindings.keys(Action::NextTrack),
            &[KeyBind::parse("n").unwrap()]
        );
    }

    #[test]
    fn invalid_key_string_is_rejected_by_parser() {
        let err = KeyBind::parse("not_a_real_key").unwrap_err();
        assert!(err.contains("unknown key binding"), "unexpected error: {err}");
    }

    #[test]
    fn save_only_writes_overrides_and_preserves_live_disk_edits() {
        let dir = std::env::temp_dir().join(format!(
            "ytuff_cfg_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = AppPaths {
            config_dir: dir.clone(),
            data_dir: dir.clone(),
            cache_dir: dir.clone(),
            config_file: dir.join("config.json"),
            playlists_file: dir.join("playlists.json"),
            lyrics_dir: dir.join("lyrics"),
            downloads_dir: dir.join("downloads"),
        };

        // 1. Default config does not freeze default keybindings on disk.
        let mut cfg = AppConfig::load(&paths).unwrap();
        let disk_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&paths.config_file).unwrap()).unwrap();
        assert!(disk_json.get("keybindings").is_none());

        // 2. Saving with one override only writes that override, leaving other actions omitted.
        let mut overrides = BTreeMap::new();
        overrides.insert(Action::VolumeDown, vec![KeyBind::parse("_").unwrap()]);
        cfg.keybindings = Keybindings::from_overrides(overrides).unwrap();
        cfg.save(&paths).unwrap();
        let disk_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&paths.config_file).unwrap()).unwrap();
        let kb_map = disk_json["keybindings"].as_object().unwrap();
        assert_eq!(kb_map.len(), 1);
        assert_eq!(kb_map["volume_down"], serde_json::json!("_"));

        // 3. Reload, simulate live user edit on disk, then save another setting -> disk edit survives.
        let mut loaded = AppConfig::load(&paths).unwrap();
        let mut edited = disk_json.clone();
        edited["keybindings"] = serde_json::json!({ "volume_down": "v" });
        fs::write(&paths.config_file, serde_json::to_vec_pretty(&edited).unwrap()).unwrap();

        loaded.show_buffering_status = false;
        loaded.save(&paths).unwrap();

        let after_save: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&paths.config_file).unwrap()).unwrap();
        assert_eq!(after_save["show_buffering_status"], serde_json::json!(false));
        assert_eq!(
            after_save["keybindings"],
            serde_json::json!({ "volume_down": "v" })
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn altgr_default_punctuation_keys_match() {
        let km = Keybindings::default();
        for mods in [
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            KeyModifiers::ALT,
        ] {
            assert_eq!(
                km.action_for_key(&KeyEvent::new(KeyCode::Char('/'), mods)),
                Some(Action::Search)
            );
            assert_eq!(
                km.action_for_key(&KeyEvent::new(KeyCode::Char('?'), mods)),
                Some(Action::Help)
            );
            assert_eq!(
                km.action_for_key(&KeyEvent::new(KeyCode::Char('+'), mods)),
                Some(Action::VolumeUp)
            );
            assert_eq!(
                km.action_for_key(&KeyEvent::new(KeyCode::Char('='), mods)),
                Some(Action::VolumeUp)
            );
        }
    }

    #[test]
    fn keybind_parse_and_display_roundtrip() {
        for raw in [
            "n", "N", "?", "+", "Space", "Enter", "Esc", "Backspace", "Tab", "Left", "Right",
            "Up", "Down", "F1", "F12", "Ctrl+n", "Alt+p",
        ] {
            let parsed = KeyBind::parse(raw).unwrap();
            assert_eq!(parsed.to_string(), raw);
        }
        assert_eq!(KeyBind::parse(" ").unwrap().to_string(), "Space");
        assert_eq!(KeyBind::parse("Shift+n").unwrap().to_string(), "N");
        assert_eq!(KeyBind::parse("Shift+Tab").unwrap().to_string(), "BackTab");
        assert!(KeyBind::parse("").is_err());
    }

    #[test]
    fn conflicting_fallback_never_leaves_two_actions_on_one_key() {
        let dir = std::env::temp_dir().join(format!(
            "ytuff_conflict_load_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = AppPaths {
            config_dir: dir.clone(),
            data_dir: dir.clone(),
            cache_dir: dir.clone(),
            config_file: dir.join("config.json"),
            playlists_file: dir.join("playlists.json"),
            lyrics_dir: dir.join("lyrics"),
            downloads_dir: dir.join("downloads"),
        };
        fs::create_dir_all(&dir).unwrap();

        let mut raw = serde_json::to_value(AppConfig::default()).unwrap();
        raw["keybindings"] = serde_json::json!({
            "next_track": "p",
            "cycle_repeat": "n"
        });
        fs::write(&paths.config_file, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();

        let cfg = AppConfig::load(&paths).unwrap();
        cfg.keybindings
            .validate()
            .expect("loaded config must never assign two actions to the same key");
        assert_eq!(
            cfg.keybindings.keys(Action::NextTrack),
            &[KeyBind::parse("n").unwrap()]
        );
        assert_eq!(
            cfg.keybindings.keys(Action::CycleRepeat),
            &[KeyBind::parse("R").unwrap()]
        );
        assert_eq!(cfg.keybindings.warnings().len(), 2);

        // Also check when an earlier override targets the fallback default of a later conflicting override.
        raw["keybindings"] = serde_json::json!({
            "switch_mode": "n",
            "next_track": "p"
        });
        fs::write(&paths.config_file, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();
        let cfg2 = AppConfig::load(&paths).unwrap();
        cfg2.keybindings
            .validate()
            .expect("loaded config must keep unique keys across all actions");
        assert_eq!(
            cfg2.keybindings.keys(Action::SwitchMode),
            &[KeyBind::parse("s").unwrap()]
        );
        assert_eq!(
            cfg2.keybindings.keys(Action::NextTrack),
            &[KeyBind::parse("n").unwrap()]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unworkable_keybindings_are_rejected_and_warned() {
        for invalid in [
            "Shift+Left",
            "Shift+Right",
            "Shift+1",
            "Shift+/",
            "Ctrl+Shift+n",
            "Alt+Shift+n",
            "Ctrl+Shift+Tab",
            "Ctrl+m",
            "Ctrl+M",
            "Ctrl+i",
            "Ctrl+I",
            "Ctrl+/",
            "Control+/",
            "Ctrl+?",
            "Ctrl+1",
            "Ctrl+Alt+/",
            "Ctrl+Enter",
            "Ctrl+Return",
            "Control+Enter",
            "Ctrl+Tab",
            "Ctrl+BackTab",
            "Ctrl+Esc",
            "Ctrl+Backspace",
            "Ctrl+Alt+Enter",
        ] {
            assert!(
                KeyBind::parse(invalid).is_err(),
                "expected '{invalid}' to be rejected"
            );
        }

        // Valid bindings remain accepted.
        for valid in ["Ctrl+Space", "Ctrl+Left", "Ctrl+F1", "Alt+/", "Alt+Enter"] {
            assert!(
                KeyBind::parse(valid).is_ok(),
                "expected '{valid}' to be accepted"
            );
        }

        // Ctrl+<uppercase> normalizes to Ctrl+<lowercase> so it matches Ctrl+n uniformly.
        assert_eq!(
            KeyBind::parse("Ctrl+N").unwrap(),
            KeyBind::parse("Ctrl+n").unwrap()
        );

        let mut value = serde_json::to_value(AppConfig::default()).unwrap();
        value["keybindings"] = serde_json::json!({
            "seek_backward_5": "Shift+Left",
            "next_track": "Ctrl+Shift+n",
            "play_or_open": "Ctrl+m",
            "lyrics": "Ctrl+i",
            "search": "Ctrl+/",
            "add_to_queue": "Ctrl+Enter"
        });
        let cfg = serde_json::from_value::<AppConfig>(value).unwrap();
        assert_eq!(cfg.keybindings.warnings().len(), 6);
        assert_eq!(
            cfg.keybindings.keys(Action::SeekBackward5),
            &[KeyBind::parse("Left").unwrap()]
        );
        assert_eq!(
            cfg.keybindings.keys(Action::NextTrack),
            &[KeyBind::parse("n").unwrap()]
        );
        assert_eq!(
            cfg.keybindings.keys(Action::PlayOrOpen),
            &[KeyBind::parse("Enter").unwrap()]
        );
        assert_eq!(
            cfg.keybindings.keys(Action::Lyrics),
            &[KeyBind::parse("y").unwrap()]
        );
        assert_eq!(
            cfg.keybindings.keys(Action::Search),
            &[KeyBind::parse("/").unwrap()]
        );
        assert_eq!(
            cfg.keybindings.keys(Action::AddToQueue),
            &[KeyBind::parse("a").unwrap()]
        );
    }

    #[test]
    fn syntax_error_in_keybindings_fails_load_and_wrong_type_uses_defaults() {
        let dir = std::env::temp_dir().join(format!(
            "ytuff_syntax_err_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = AppPaths {
            config_dir: dir.clone(),
            data_dir: dir.clone(),
            cache_dir: dir.clone(),
            config_file: dir.join("config.json"),
            playlists_file: dir.join("playlists.json"),
            lyrics_dir: dir.join("lyrics"),
            downloads_dir: dir.join("downloads"),
        };
        fs::create_dir_all(&dir).unwrap();

        // 1. JSON syntax typo inside keybindings (even as the last key) must error, not load defaults.
        let base = serde_json::to_string_pretty(&AppConfig::default()).unwrap();
        let insert_at = base.rfind('}').unwrap();
        let bad_trailing_comma = format!(
            "{},\n  \"keybindings\": {{\n    \"next_track\": \"x\",\n  }}\n}}",
            &base[..insert_at].trim_end()
        );
        fs::write(&paths.config_file, &bad_trailing_comma).unwrap();
        assert!(
            AppConfig::load(&paths).is_err(),
            "trailing comma inside keybindings must fail config load"
        );
        assert_eq!(
            fs::read_to_string(&paths.config_file).unwrap(),
            bad_trailing_comma
        );

        let bad_array_comma = format!(
            "{},\n  \"keybindings\": {{\n    \"next_track\": [\"x\",]\n  }}\n}}",
            &base[..insert_at].trim_end()
        );
        fs::write(&paths.config_file, &bad_array_comma).unwrap();
        assert!(
            AppConfig::load(&paths).is_err(),
            "trailing comma inside keybindings array must fail config load"
        );

        // 2. Syntactically valid JSON with wrong type for `keybindings` warns and uses defaults,
        //    and an unrelated save preserves the on-disk entry rather than wiping it.
        let mut wrong_type = serde_json::to_value(AppConfig::default()).unwrap();
        wrong_type["keybindings"] = serde_json::json!(["next_track"]);
        fs::write(
            &paths.config_file,
            serde_json::to_vec_pretty(&wrong_type).unwrap(),
        )
        .unwrap();

        let mut loaded = AppConfig::load(&paths).unwrap();
        assert_eq!(loaded.keybindings.keys(Action::NextTrack), &[KeyBind::parse("n").unwrap()]);
        assert_eq!(loaded.keybindings.warnings().len(), 1);

        loaded.autoplay = true;
        loaded.save(&paths).unwrap();
        let after_save: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&paths.config_file).unwrap()).unwrap();
        assert_eq!(after_save["autoplay"], serde_json::json!(true));
        assert_eq!(after_save["keybindings"], serde_json::json!(["next_track"]));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_errors_without_overwriting_malformed_disk_config() {
        let dir = std::env::temp_dir().join(format!(
            "ytuff_malformed_save_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = AppPaths {
            config_dir: dir.clone(),
            data_dir: dir.clone(),
            cache_dir: dir.clone(),
            config_file: dir.join("config.json"),
            playlists_file: dir.join("playlists.json"),
            lyrics_dir: dir.join("lyrics"),
            downloads_dir: dir.join("downloads"),
        };
        fs::create_dir_all(&dir).unwrap();

        let mut initial = serde_json::to_value(AppConfig::default()).unwrap();
        initial["keybindings"] = serde_json::json!({
            "next_track": "x",
            "volume_down": "_"
        });
        fs::write(
            &paths.config_file,
            serde_json::to_vec_pretty(&initial).unwrap(),
        )
        .unwrap();

        let mut cfg = AppConfig::load(&paths).unwrap();
        assert!(cfg.keybindings.warnings().is_empty());
        assert_eq!(
            cfg.keybindings.keys(Action::NextTrack),
            &[KeyBind::parse("x").unwrap()]
        );

        // Simulate a live user edit leaving malformed JSON on disk (e.g. `"next_track": "x",}`).
        let base = serde_json::to_string_pretty(&AppConfig::default()).unwrap();
        let insert_at = base.rfind('}').unwrap();
        let malformed = format!(
            "{},\n  \"keybindings\": {{\n    \"next_track\": \"x\",}}\n}}",
            &base[..insert_at].trim_end()
        );
        assert!(serde_json::from_str::<serde_json::Value>(&malformed).is_err());
        fs::write(&paths.config_file, &malformed).unwrap();
        let malformed_bytes = fs::read(&paths.config_file).unwrap();

        // Triggering a save (such as pressing B for buffering status) must fail and leave disk untouched.
        cfg.show_buffering_status = false;
        assert!(
            cfg.save(&paths).is_err(),
            "save must return an error when on-disk config.json is malformed"
        );
        assert_eq!(
            fs::read(&paths.config_file).unwrap(),
            malformed_bytes,
            "malformed config.json must remain byte-for-byte unchanged"
        );

        // Non-object JSON on disk must also error without overwriting.
        let non_object = "[]";
        fs::write(&paths.config_file, non_object).unwrap();
        assert!(cfg.save(&paths).is_err());
        assert_eq!(fs::read(&paths.config_file).unwrap(), non_object.as_bytes());

        // Once the user fixes the JSON syntax error, save succeeds and preserves the live edit.
        let fixed = format!(
            "{},\n  \"keybindings\": {{\n    \"next_track\": \"w\"\n  }}\n}}",
            &base[..insert_at].trim_end()
        );
        fs::write(&paths.config_file, &fixed).unwrap();
        cfg.save(&paths).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&paths.config_file).unwrap()).unwrap();
        assert_eq!(saved["show_buffering_status"], serde_json::json!(false));
        assert_eq!(
            saved["keybindings"],
            serde_json::json!({ "next_track": "w" })
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
