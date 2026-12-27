use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Local};
use serde::de::DeserializeOwned;
use serde::Serialize;
use uuid::Uuid;

use crate::models::{AppSettings, HistoryEntry, TransferLogEntry};
use crate::receive::ReceiveState;

pub fn default_data_root() -> PathBuf {
    dirs::config_dir()
        .or_else(dirs::data_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ShanchuanRust")
}

#[derive(Debug, Clone)]
pub struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    pub fn new(root: &Path) -> Self {
        Self {
            path: root.join("settings.json"),
        }
    }

    pub fn load(&self) -> Result<AppSettings, String> {
        if !self.path.exists() {
            return Ok(AppSettings::default());
        }
        read_json(&self.path)
    }

    pub fn save(&self, settings: &AppSettings) -> Result<(), String> {
        write_json_atomic(&self.path, settings)
    }
}

#[derive(Debug, Clone)]
pub struct HistoryStore {
    path: PathBuf,
    media_dir: PathBuf,
}

impl HistoryStore {
    pub fn new(root: &Path) -> Self {
        Self {
            path: root.join("history.json"),
            media_dir: root.join("Media"),
        }
    }

    pub fn media_dir(&self) -> &Path {
        &self.media_dir
    }

    pub fn load(&self) -> Result<Vec<HistoryEntry>, String> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        read_json(&self.path)
    }

    pub fn save(&self, entries: &[HistoryEntry]) -> Result<(), String> {
        write_json_atomic(&self.path, entries)
    }

    pub fn prune(
        entries: Vec<HistoryEntry>,
        ttl_days: u32,
        now: DateTime<Local>,
    ) -> Vec<HistoryEntry> {
        let cutoff = now - Duration::days(i64::from(ttl_days.max(1)));
        entries.into_iter().filter(|e| e.date >= cutoff).collect()
    }

    pub fn new_image_path(&self) -> Result<PathBuf, String> {
        fs::create_dir_all(&self.media_dir).map_err(|e| e.to_string())?;
        Ok(self
            .media_dir
            .join(format!("{}.png", Uuid::new_v4().simple())))
    }

    pub fn remove_unreferenced_media(&self, entries: &[HistoryEntry]) -> Result<(), String> {
        if !self.media_dir.exists() {
            return Ok(());
        }
        let referenced: HashSet<String> = entries
            .iter()
            .flat_map(|e| e.paths.iter())
            .map(|p| p.to_lowercase())
            .collect();
        for item in fs::read_dir(&self.media_dir).map_err(|e| e.to_string())? {
            let entry = item.map_err(|e| e.to_string())?;
            let path = entry.path();
            if path.is_file() && !referenced.contains(&path.to_string_lossy().to_lowercase()) {
                let _ = fs::remove_file(path);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct TransferLogStore {
    path: PathBuf,
    limit: usize,
}

impl TransferLogStore {
    pub fn new(root: &Path, limit: usize) -> Self {
        Self {
            path: root.join("transfer-logs.json"),
            limit,
        }
    }

    pub fn load(&self) -> Result<Vec<TransferLogEntry>, String> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let mut items: Vec<TransferLogEntry> = read_json(&self.path)?;
        items.truncate(self.limit);
        Ok(items)
    }

    pub fn save(&self, entries: &[TransferLogEntry]) -> Result<(), String> {
        let slice = if entries.len() > self.limit {
            &entries[..self.limit]
        } else {
            entries
        };
        write_json_atomic(&self.path, slice)
    }
}

#[derive(Debug, Clone)]
pub struct ReceiveStateStore {
    path: PathBuf,
    processed_limit: usize,
}

impl ReceiveStateStore {
    pub fn new(root: &Path) -> Self {
        Self {
            path: root.join("receive-state.json"),
            processed_limit: 4096,
        }
    }

    pub fn load(&self, endpoint_key: &str) -> Result<ReceiveState, String> {
        if !self.path.exists() {
            return Ok(ReceiveState {
                endpoint_key: endpoint_key.to_string(),
                ..Default::default()
            });
        }
        let mut state: ReceiveState = read_json(&self.path)?;
        if state.endpoint_key != endpoint_key {
            return Ok(ReceiveState {
                endpoint_key: endpoint_key.to_string(),
                ..Default::default()
            });
        }
        trim_processed(&mut state.processed_controls, self.processed_limit);
        state.pending_cleanup.retain(|_, v| !v.is_empty());
        Ok(state)
    }

    pub fn save(&self, state: &mut ReceiveState) -> Result<(), String> {
        trim_processed(&mut state.processed_controls, self.processed_limit);
        write_json_atomic(&self.path, state)
    }
}

fn trim_processed(items: &mut Vec<String>, limit: usize) {
    let mut seen = HashSet::new();
    items.retain(|item| !item.is_empty() && seen.insert(item.clone()));
    if items.len() > limit {
        let drain_count = items.len() - limit;
        items.drain(0..drain_count);
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let raw = fs::read_to_string(path).map_err(|e| e.to_string())?;
    serde_json::from_str(&raw).map_err(|e| e.to_string())
}

fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "invalid storage path".to_string())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = parent.join(format!(".{}.tmp", Uuid::new_v4().simple()));
    let json = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    fs::write(&tmp, json).map_err(|e| e.to_string())?;
    if let Err(err) = fs::rename(&tmp, path) {
        // On Windows rename over existing file can fail if target exists; remove then retry.
        let _ = fs::remove_file(path);
        if let Err(err2) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("{err} / {err2}"));
        }
    }
    Ok(())
}
