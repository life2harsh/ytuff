use crate::appdata::AppPaths;
use crate::core::track::Track;
use crate::sources::local;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const CACHE_VERSION: u32 = 1;
const CACHE_FILE_NAME: &str = "library-cache.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedTrack {
    modified_secs: u64,
    file_len: u64,
    track: Track,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct LibraryCache {
    version: u32,
    #[serde(default)]
    files: HashMap<String, CachedTrack>,
}

impl Default for LibraryCache {
    fn default() -> Self {
        Self {
            version: CACHE_VERSION,
            files: HashMap::new(),
        }
    }
}

pub fn scan_paths_cached(paths: &AppPaths, roots: &[PathBuf]) -> Result<Vec<Track>> {
    paths.ensure()?;

    let mut cache = load_cache(paths);
    let mut dirty = false;
    let mut tracks = Vec::new();
    let mut seen = HashSet::new();

    for root in roots {
        if !root.exists() || !root.is_dir() {
            continue;
        }

        for entry in walkdir::WalkDir::new(root)
            .follow_links(true)
            .into_iter()
            .filter_map(|entry| entry.ok())
        {
            let path = entry.path();
            if !path.is_file() || !is_audio_file(path) {
                continue;
            }

            let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            seen.insert(cache_key(&canonical));

            let (track, changed) = cached_or_read_track(&mut cache, &canonical)?;
            dirty |= changed;
            tracks.push(track);
        }
    }

    let before = cache.files.len();
    cache.files.retain(|key, _| seen.contains(key));
    if cache.files.len() != before {
        dirty = true;
    }

    if dirty {
        save_cache(paths, &cache)?;
    }

    Ok(tracks)
}

fn cached_or_read_track(cache: &mut LibraryCache, canonical: &Path) -> Result<(Track, bool)> {
    let key = cache_key(canonical);
    let metadata = fs::metadata(canonical)
        .with_context(|| format!("Could not read metadata for {}", canonical.display()))?;

    let modified_secs = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or_default();

    let file_len = metadata.len();

    if let Some(cached) = cache.files.get(&key) {
        if cached.modified_secs == modified_secs && cached.file_len == file_len {
            return Ok((cached.track.clone(), false));
        }
    }

    let track = local::track_from_file(canonical)?;

    cache.files.insert(
        key,
        CachedTrack {
            modified_secs,
            file_len,
            track: track.clone(),
        },
    );

    Ok((track, true))
}

fn load_cache(paths: &AppPaths) -> LibraryCache {
    let path = cache_path(paths);

    let Ok(txt) = fs::read_to_string(path) else {
        return LibraryCache::default();
    };

    let Ok(cache) = serde_json::from_str::<LibraryCache>(&txt) else {
        return LibraryCache::default();
    };

    if cache.version == CACHE_VERSION {
        cache
    } else {
        LibraryCache::default()
    }
}

fn save_cache(paths: &AppPaths, cache: &LibraryCache) -> Result<()> {
    paths.ensure()?;

    let path = cache_path(paths);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(cache)?)?;

    if path.exists() {
        let _ = fs::remove_file(&path);
    }

    fs::rename(&tmp, &path)
        .with_context(|| format!("Could not write library cache to {}", path.display()))
}

fn cache_path(paths: &AppPaths) -> PathBuf {
    paths.cache_dir.join(CACHE_FILE_NAME)
}

fn cache_key(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

fn is_audio_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    matches!(
        ext.as_str(),
        "mp3" | "flac" | "wav" | "m4a" | "ogg" | "aac" | "opus" | "wma"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_paths(tag: &str) -> (PathBuf, AppPaths) {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ytuff-libcache-{}-{}-{}",
            tag,
            std::process::id(),
            unique
        ));

        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let cache_dir = root.join("cache");

        let paths = AppPaths {
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            cache_dir: cache_dir.clone(),
            config_file: config_dir.join("config.json"),
            playlists_file: data_dir.join("playlists.json"),
            lyrics_dir: cache_dir.join("lyrics"),
            downloads_dir: data_dir.join("downloads"),
        };

        (root, paths)
    }

    fn write_audio(dir: &Path, name: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(name), b"").unwrap();
    }

    #[test]
    fn rescan_drops_deleted_files() {
        let (root, paths) = temp_paths("deleted");
        let music = root.join("music");
        for name in ["a.mp3", "b.mp3", "c.mp3"] {
            write_audio(&music, name);
        }

        let first = scan_paths_cached(&paths, std::slice::from_ref(&music)).unwrap();
        assert_eq!(first.len(), 3);
        assert_eq!(load_cache(&paths).files.len(), 3);

        fs::remove_file(music.join("b.mp3")).unwrap();

        let second = scan_paths_cached(&paths, std::slice::from_ref(&music)).unwrap();
        assert_eq!(second.len(), 2);
        assert_eq!(load_cache(&paths).files.len(), 2);

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn removing_scan_path_drops_its_entries() {
        let (root, paths) = temp_paths("removed-root");
        let music = root.join("music");
        for name in ["a.mp3", "b.mp3", "c.mp3"] {
            write_audio(&music, name);
        }

        scan_paths_cached(&paths, std::slice::from_ref(&music)).unwrap();
        assert_eq!(load_cache(&paths).files.len(), 3);

        let remaining = scan_paths_cached(&paths, &[]).unwrap();
        assert!(remaining.is_empty());
        assert!(load_cache(&paths).files.is_empty());

        fs::remove_dir_all(&root).ok();
    }
}
