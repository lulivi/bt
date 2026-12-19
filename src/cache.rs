// SPDX-FileCopyrightText: 2026 Lorena Jiménez, Luis Liñán
// SPDX-License-Identifier: MIT

//! Downloaded audio and its last-use times, shared by Entries for the same Song.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::youtube;

/// Prefix reserved for a download's temporary directory.
pub const DOWNLOAD_PREFIX: &str = ".bt-download-";

/// The audio files in one bt instance's cache directory.
pub struct Cache {
    /// What to keep outside the protected prefetch window, including the window's size.
    max_bytes: u64,
    /// Total size of the indexed audio.
    bytes: u64,
    /// Files indexed by their paths, including audio orphaned by removed Entries.
    files: HashMap<PathBuf, Audio>,
}

/// What eviction needs to know about a single file.
struct Audio {
    /// The Song ID from the file name.
    id: String,
    /// File size in bytes.
    bytes: u64,
    /// Last time the audio was used or, for older caches, downloaded.
    used: SystemTime,
}

impl Cache {
    /// Indexes audio from previous runs and removes abandoned staging directories and info JSONs.
    pub fn open(dir: &Path, max_bytes: u64) -> Self {
        let mut cache = Self {
            max_bytes,
            bytes: 0,
            files: HashMap::new(),
        };
        match fs::read_dir(dir) {
            Ok(entries) => {
                for entry in entries {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) => {
                            tracing::warn!("reading the audio cache: {error}");
                            continue;
                        }
                    };
                    let path = entry.path();
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .ends_with(youtube::INFO_JSON)
                    {
                        if let Err(error) = fs::remove_file(&path) {
                            tracing::warn!("removing {}: {error}", path.display());
                        }
                    } else if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(DOWNLOAD_PREFIX)
                        && entry.file_type().is_ok_and(|kind| kind.is_dir())
                    {
                        if let Err(error) = fs::remove_dir_all(&path) {
                            tracing::warn!("removing {}: {error}", path.display());
                        }
                    } else {
                        cache.insert(&path);
                    }
                }
            }
            Err(error) => tracing::warn!("reading {}: {error}", dir.display()),
        }
        cache
    }

    /// Indexes a completed download, or a file found on startup.
    pub fn insert(&mut self, path: &Path) {
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            return;
        };
        if !youtube::is_video_id(id)
            || !path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    !ext.is_empty() && ext.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
        {
            return;
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if !meta.is_file() {
            return;
        }
        let audio = Audio {
            id: id.to_owned(),
            bytes: meta.len(),
            used: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        };
        self.bytes += audio.bytes;
        if let Some(old) = self.files.insert(path.to_owned(), audio) {
            self.bytes -= old.bytes;
        }
    }

    /// Returns a cached file for this Song, even if its original Entry is gone.
    pub fn find(&self, id: &str) -> Option<PathBuf> {
        self.files
            .iter()
            .filter(|(path, audio)| audio.id == id && path.is_file())
            .max_by_key(|(path, audio)| (audio.used, *path))
            .map(|(path, _)| path.clone())
    }

    /// Records that the Radio used this file, including across restarts.
    pub fn touch(&mut self, path: &Path) {
        if let Some(audio) = self.files.get_mut(path) {
            audio.used = SystemTime::now();
            if let Err(error) = File::open(path).and_then(|file| file.set_modified(audio.used)) {
                tracing::warn!("recording use of {}: {error}", path.display());
            }
        }
    }

    /// Evicts the oldest unprotected audio first and returns its paths.
    pub fn trim(&mut self, protected: &HashSet<&str>) -> Vec<PathBuf> {
        if self.bytes <= self.max_bytes {
            return Vec::new();
        }
        let mut candidates: Vec<_> = self
            .files
            .iter()
            .filter(|(_, audio)| !protected.contains(audio.id.as_str()))
            .map(|(path, audio)| (audio.used, path.clone()))
            .collect();
        candidates.sort_unstable();
        let mut evicted = Vec::new();
        for (_, path) in candidates {
            if self.bytes <= self.max_bytes {
                break;
            }
            if let Err(error) = fs::remove_file(&path)
                && error.kind() != ErrorKind::NotFound
            {
                tracing::warn!("evicting {}: {error}", path.display());
                continue;
            }
            if let Some(audio) = self.files.remove(&path) {
                self.bytes -= audio.bytes;
                evicted.push(path);
            }
        }
        evicted
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn evicts_by_last_use_across_restarts_and_keeps_protected_audio() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("aaaaaaaaaaa.webm");
        let b = dir.path().join("bbbbbbbbbbb.webm");
        let c = dir.path().join("ccccccccccc.webm");
        let unrelated = dir.path().join("notes.txt");
        let info = dir.path().join("ddddddddddd.info.json");
        fs::write(&info, "{}").unwrap();
        for (path, seconds) in [(&a, 1), (&b, 2), (&c, 3), (&unrelated, 4)] {
            fs::write(path, [0; 8]).unwrap();
            File::open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        }

        let mut cache = Cache::open(dir.path(), 16);
        cache.touch(&a);
        assert!(!info.exists());
        let mut restored = Cache::open(dir.path(), 16);
        assert_eq!(restored.trim(&["ccccccccccc"].into()), [b]);
        assert_eq!(restored.find("aaaaaaaaaaa"), Some(a.clone()));
        assert!(c.is_file());
        assert!(unrelated.is_file());

        let mut zero = Cache::open(dir.path(), 0);
        assert_eq!(zero.trim(&["ccccccccccc"].into()), [a]);
        assert!(c.is_file());
    }
}
