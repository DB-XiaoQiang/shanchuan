use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ftp_client::{FtpClient, FtpConfig, FtpSessionPool};
use crate::i18n::{tr, tr_fmt, Language};
use crate::models::{
    validate_protocol_name, validate_remote_directory, AppSettings, HistoryEntry, HistoryKind,
    ReceiveConflictPolicy,
};
use crate::network_policy::{require_receive, resolve_receive_directory};
use crate::preparation::{compute_file_md5, is_office_file, remove_extension};
use crate::safe_zip::{extract_safe_zip_with_progress, validate_windows_local_name};
use crate::stores::ReceiveStateStore;
use crate::transfer::validate_credentials;

const MAX_CONTROL_BYTES: u64 = 16 * 1024 * 1024;
const PROGRESS_THROTTLE: Duration = Duration::from_millis(80);
const REPLACE_BACKUP_PREFIX: &str = ".shanchuan-replace-";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ReceiveState {
    pub endpoint_key: String,
    pub processed_controls: Vec<String>,
    pub pending_cleanup: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct ReceiveFailure {
    pub control_name: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct ReceiveBatchResult {
    pub received: Vec<HistoryEntry>,
    pub failures: Vec<ReceiveFailure>,
    pub warnings: Vec<String>,
    pub discovered_count: usize,
}

#[derive(Debug, Clone)]
pub enum ReceiveProgressEvent {
    /// Emitted when a file/folder delivery begins downloading (plain text does not emit this).
    Started {
        control_name: String,
        title: String,
        total_bytes: Option<u64>,
        remaining_controls: usize,
    },
    /// Throttled byte progress while downloading remote entities.
    Downloading {
        control_name: String,
        title: String,
        current_item: String,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        fraction: Option<f64>,
        remaining_controls: usize,
    },
    /// Computing MD5 checksum of a downloaded payload.
    Verifying {
        control_name: String,
        title: String,
        current_item: String,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        remaining_controls: usize,
    },
    /// Extracting a received folder ZIP archive.
    Extracting {
        control_name: String,
        title: String,
        current_item: String,
        extracted_files: usize,
        total_files: usize,
        extracted_bytes: u64,
        total_bytes: u64,
        remaining_controls: usize,
    },
    /// One control item has been committed locally and recorded in receive state.
    ItemReceived {
        entry: HistoryEntry,
        is_file_transfer: bool,
        remaining_controls: usize,
    },
    /// One control item failed; remote files were kept on the server.
    ItemFailed {
        failure: ReceiveFailure,
        is_file_transfer: bool,
    },
}

struct RemoteEntity {
    local_name: String,
    remote_path: String,
    expected_md5: String,
    is_folder: bool,
}

struct PreparedEntity {
    local_name: String,
    local_path: PathBuf,
    is_folder: bool,
}

struct ReceivedItem {
    entry: HistoryEntry,
    entity_paths: Vec<String>,
    is_file_transfer: bool,
    warnings: Vec<String>,
}

pub struct FtpReceiveService {
    state_store: ReceiveStateStore,
}

impl FtpReceiveService {
    pub fn new(state_store: ReceiveStateStore) -> Self {
        Self { state_store }
    }

    pub fn receive_pending(
        &self,
        settings: &AppSettings,
        password: &str,
        cancel: &AtomicBool,
        lang: Language,
    ) -> Result<ReceiveBatchResult, String> {
        self.receive_pending_with_progress(settings, password, cancel, lang, |_| {})
    }

    pub fn receive_pending_with_progress<F>(
        &self,
        settings: &AppSettings,
        password: &str,
        cancel: &AtomicBool,
        lang: Language,
        on_event: F,
    ) -> Result<ReceiveBatchResult, String>
    where
        F: FnMut(ReceiveProgressEvent),
    {
        self.receive_pending_with_pool(settings, password, None, cancel, lang, on_event)
    }

    pub fn receive_pending_with_pool<F>(
        &self,
        settings: &AppSettings,
        password: &str,
        pool: Option<&FtpSessionPool>,
        cancel: &AtomicBool,
        lang: Language,
        mut on_event: F,
    ) -> Result<ReceiveBatchResult, String>
    where
        F: FnMut(ReceiveProgressEvent),
    {
        require_receive(settings, lang)?;
        validate_credentials(settings, password, lang)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(tr(lang, "err.cancelled"));
        }

        let receive_dir = resolve_receive_directory(&settings.receive_directory);
        cleanup_stale_replace_backups(&receive_dir);

        let system_dir = format!("{}/system_temp", settings.directory.trim_end_matches('/'));
        let endpoint_key = endpoint_key(settings);
        let session_key = format!(
            "{}:{}:{}:{}",
            settings.host.trim(),
            settings.port,
            settings.username,
            password
        );
        let mut state = self.state_store.load(&endpoint_key)?;
        let mut result = ReceiveBatchResult::default();

        let config = FtpConfig {
            host: settings.host.trim().to_string(),
            port: settings.port,
            username: settings.username.clone(),
            password: password.to_string(),
            connect_timeout: Duration::from_secs(15),
            io_timeout: Duration::from_secs(60),
            deadline: None,
        };

        let cached_client = pool.and_then(|p| p.take(&session_key, Duration::from_secs(90)));
        let reused_session = cached_client.is_some();
        let mut client = match cached_client {
            Some(c) => c,
            None => FtpClient::connect_with_cancel(&config, cancel, lang)?,
        };

        // List pending control files; if a reused idle session was closed by the server,
        // transparently reconnect once and retry cleanly.
        let listing = match client.nlst_with_cancel(&system_dir, cancel, lang) {
            Ok(list) => list,
            Err(_) if reused_session && !cancel.load(Ordering::Relaxed) => {
                drop(client);
                client = FtpClient::connect_with_cancel(&config, cancel, lang)?;
                client.nlst_with_cancel(&system_dir, cancel, lang)?
            }
            Err(err) => return Err(err),
        };

        // Retry cleaning up any remote items whose deletion previously failed.
        let pending_keys: Vec<String> = state.pending_cleanup.keys().cloned().collect();
        if !pending_keys.is_empty() {
            for key in pending_keys {
                let warns = cleanup_one(&mut state, &mut client, &key, lang);
                result.warnings.extend(warns);
            }
            if let Err(err) = self.state_store.save(&mut state) {
                result.warnings.push(err);
            }
        }

        let mut controls: Vec<String> = listing
            .into_iter()
            .map(|p| remote_basename(&p).to_string())
            .filter(|name| is_control_file(name, &settings.text_remote_name))
            .collect();
        controls.sort_by_key(|name| parse_timestamp(name, &settings.text_remote_name));
        controls.dedup();
        result.discovered_count = controls.len();

        let pending_controls: Vec<String> = controls
            .into_iter()
            .filter(|c| !state.processed_controls.iter().any(|p| p == c))
            .collect();

        let mut session_healthy = true;
        for (idx, control_name) in pending_controls.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                client.quit();
                return Err(tr(lang, "err.cancelled"));
            }
            let remaining_controls = pending_controls.len().saturating_sub(idx + 1);
            let control_ts = parse_timestamp(control_name, &settings.text_remote_name);
            let control_path = format!("{system_dir}/{control_name}");
            let mut started_file_transfer = false;

            match receive_one(
                &mut client,
                settings,
                control_name,
                control_ts,
                &control_path,
                &receive_dir,
                remaining_controls,
                cancel,
                lang,
                |ev| {
                    if matches!(ev, ReceiveProgressEvent::Started { .. }) {
                        started_file_transfer = true;
                    }
                    on_event(ev);
                },
            ) {
                Ok(item) => {
                    result.warnings.extend(item.warnings);
                    let mut to_delete = vec![control_path];
                    to_delete.extend(item.entity_paths);
                    state.processed_controls.push(control_name.clone());
                    state
                        .pending_cleanup
                        .insert(control_name.clone(), to_delete);

                    if let Err(err) = self.state_store.save(&mut state) {
                        state.processed_controls.pop();
                        state.pending_cleanup.remove(control_name);
                        result.warnings.push(err);
                        on_event(ReceiveProgressEvent::ItemReceived {
                            entry: item.entry.clone(),
                            is_file_transfer: item.is_file_transfer,
                            remaining_controls,
                        });
                        result.received.push(item.entry);
                        continue;
                    }

                    let cleanup_warns = cleanup_one(&mut state, &mut client, control_name, lang);
                    if cleanup_warns.is_empty() {
                        if let Err(err) = self.state_store.save(&mut state) {
                            result.warnings.push(err);
                        }
                    } else {
                        result.warnings.extend(cleanup_warns);
                    }
                    on_event(ReceiveProgressEvent::ItemReceived {
                        entry: item.entry.clone(),
                        is_file_transfer: item.is_file_transfer,
                        remaining_controls,
                    });
                    result.received.push(item.entry);
                }
                Err(reason) => {
                    session_healthy = false;
                    if cancel.load(Ordering::Relaxed) {
                        client.quit();
                        return Err(tr(lang, "err.cancelled"));
                    }
                    // Never delete remote files on validation, MD5, lock, or extraction failure.
                    let failure = ReceiveFailure {
                        control_name: control_name.clone(),
                        reason,
                    };
                    on_event(ReceiveProgressEvent::ItemFailed {
                        failure: failure.clone(),
                        is_file_transfer: started_file_transfer,
                    });
                    result.failures.push(failure);
                }
            }
        }

        if session_healthy {
            if let Some(pool) = pool {
                pool.put(session_key, client);
            } else {
                client.quit();
            }
        } else {
            client.quit();
        }
        Ok(result)
    }
}

#[allow(clippy::too_many_arguments)]
fn receive_one<F>(
    client: &mut FtpClient,
    settings: &AppSettings,
    control_name: &str,
    control_ts: u64,
    control_path: &str,
    receive_dir: &Path,
    remaining_controls: usize,
    cancel: &AtomicBool,
    lang: Language,
    mut on_event: F,
) -> Result<ReceivedItem, String>
where
    F: FnMut(ReceiveProgressEvent),
{
    fs::create_dir_all(receive_dir).map_err(|e| e.to_string())?;
    let staging = receive_dir.join(format!(".shanchuan-receiving-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;

    let outcome = (|| -> Result<ReceivedItem, String> {
        let control_local = staging.join("control");
        let bytes = client.download_file(control_path, &control_local, cancel, lang)?;
        if bytes > MAX_CONTROL_BYTES {
            return Err(tr(lang, "err.control_too_large"));
        }
        let raw = fs::read(&control_local).map_err(|e| e.to_string())?;
        let content = String::from_utf8(raw).map_err(|e| e.to_string())?;

        if !content.starts_with("file=") {
            let mut entry = HistoryEntry::new_text(content);
            entry.status = "received".to_string();
            return Ok(ReceivedItem {
                entry,
                entity_paths: Vec::new(),
                is_file_transfer: false,
                warnings: Vec::new(),
            });
        }

        let entities = parse_manifest(&content, settings, lang)?;
        let title = entities
            .iter()
            .map(|e| e.local_name.as_str())
            .collect::<Vec<_>>()
            .join("、");

        // Probe remote sizes via FTP SIZE so large downloads can display percentage & total size.
        let mut probed_sizes: Vec<Option<u64>> = Vec::with_capacity(entities.len());
        for entity in &entities {
            if cancel.load(Ordering::Relaxed) {
                return Err(tr(lang, "err.cancelled"));
            }
            probed_sizes.push(client.file_size(&entity.remote_path, lang));
        }
        let known_total: Option<u64> = if probed_sizes.iter().all(Option::is_some) {
            Some(
                probed_sizes
                    .iter()
                    .filter_map(|s| *s)
                    .fold(0u64, |acc, v| acc.saturating_add(v)),
            )
        } else {
            None
        };

        on_event(ReceiveProgressEvent::Started {
            control_name: control_name.to_string(),
            title: title.clone(),
            total_bytes: known_total,
            remaining_controls,
        });

        let mut prepared = Vec::with_capacity(entities.len());
        let mut completed_bytes: u64 = 0;

        for (idx, entity) in entities.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err(tr(lang, "err.cancelled"));
            }
            let payload = staging.join(format!("payload-{idx}"));
            let mut last_emit = Instant::now() - PROGRESS_THROTTLE;
            let mut last_emitted_file_bytes: Option<u64> = None;
            let entity_size = probed_sizes[idx];

            let downloaded_this = client.download_file_with_progress(
                &entity.remote_path,
                &payload,
                cancel,
                lang,
                |file_bytes| {
                    let is_edge = file_bytes == 0
                        || entity_size.is_some_and(|expected| file_bytes >= expected);
                    if !is_edge && last_emit.elapsed() < PROGRESS_THROTTLE {
                        return;
                    }
                    last_emit = Instant::now();
                    last_emitted_file_bytes = Some(file_bytes);
                    let cumulative = completed_bytes.saturating_add(file_bytes);
                    let fraction = known_total.map(|total| {
                        if total == 0 {
                            1.0
                        } else {
                            (cumulative as f64 / total as f64).clamp(0.0, 0.999)
                        }
                    });
                    on_event(ReceiveProgressEvent::Downloading {
                        control_name: control_name.to_string(),
                        title: title.clone(),
                        current_item: entity.local_name.clone(),
                        downloaded_bytes: cumulative,
                        total_bytes: known_total,
                        fraction,
                        remaining_controls,
                    });
                },
            )?;
            completed_bytes = completed_bytes.saturating_add(downloaded_this);
            if last_emitted_file_bytes != Some(downloaded_this) {
                let fraction = known_total.map(|total| {
                    if total == 0 {
                        1.0
                    } else {
                        (completed_bytes as f64 / total as f64).clamp(0.0, 0.999)
                    }
                });
                on_event(ReceiveProgressEvent::Downloading {
                    control_name: control_name.to_string(),
                    title: title.clone(),
                    current_item: entity.local_name.clone(),
                    downloaded_bytes: completed_bytes,
                    total_bytes: known_total,
                    fraction,
                    remaining_controls,
                });
            }

            on_event(ReceiveProgressEvent::Verifying {
                control_name: control_name.to_string(),
                title: title.clone(),
                current_item: entity.local_name.clone(),
                downloaded_bytes: completed_bytes,
                total_bytes: known_total,
                remaining_controls,
            });

            let actual_md5 = compute_file_md5(&payload, cancel, lang)?;
            if !actual_md5.eq_ignore_ascii_case(&entity.expected_md5) {
                return Err(tr_fmt(
                    lang,
                    "err.md5_mismatch",
                    &[
                        &entity.local_name,
                        &entity.expected_md5.to_ascii_lowercase(),
                        &actual_md5,
                    ],
                ));
            }
            if entity.is_folder {
                let folder = staging.join(format!("folder-{idx}"));
                let mut last_zip_emit = Instant::now() - PROGRESS_THROTTLE;
                extract_safe_zip_with_progress(
                    &payload,
                    &folder,
                    cancel,
                    lang,
                    |extracted_files, total_files, extracted_bytes, total_bytes| {
                        let is_edge = extracted_files == 0 || extracted_files >= total_files;
                        if !is_edge && last_zip_emit.elapsed() < PROGRESS_THROTTLE {
                            return;
                        }
                        last_zip_emit = Instant::now();
                        on_event(ReceiveProgressEvent::Extracting {
                            control_name: control_name.to_string(),
                            title: title.clone(),
                            current_item: entity.local_name.clone(),
                            extracted_files,
                            total_files,
                            extracted_bytes,
                            total_bytes,
                            remaining_controls,
                        });
                    },
                )?;
                prepared.push(PreparedEntity {
                    local_name: entity.local_name.clone(),
                    local_path: folder,
                    is_folder: true,
                });
            } else {
                prepared.push(PreparedEntity {
                    local_name: entity.local_name.clone(),
                    local_path: payload,
                    is_folder: false,
                });
            }
        }

        let (committed_paths, commit_warnings) = commit_entities(
            &prepared,
            receive_dir,
            settings.receive_conflict_policy,
            control_ts,
            lang,
        )?;
        let entry = HistoryEntry {
            id: Uuid::new_v4(),
            date: chrono::Local::now(),
            kind: HistoryKind::File,
            content: String::new(),
            paths: committed_paths,
            status: "received".to_string(),
        };
        Ok(ReceivedItem {
            entry,
            entity_paths: entities.into_iter().map(|e| e.remote_path).collect(),
            is_file_transfer: true,
            warnings: commit_warnings,
        })
    })();

    let _ = fs::remove_dir_all(&staging);
    outcome
}

fn parse_manifest(
    content: &str,
    settings: &AppSettings,
    lang: Language,
) -> Result<Vec<RemoteEntity>, String> {
    let first_break = content
        .find(['\r', '\n'])
        .ok_or_else(|| tr(lang, "err.control_missing_ts"))?;
    let manifest = &content[5..first_break];
    let ts = content[first_break + 1..].trim();
    if ts.is_empty() || !ts.chars().all(|c| c.is_ascii_digit()) {
        return Err(tr(lang, "err.control_invalid_ts"));
    }
    if manifest.is_empty() {
        return Err(tr(lang, "err.control_empty"));
    }

    let mut entities = Vec::new();
    let mut remote_paths: HashSet<String> = HashSet::new();
    for item in manifest.split(',') {
        let parts: Vec<&str> = item.split('|').collect();
        if parts.len() != 2
            || parts[1].len() != 32
            || !parts[1].chars().all(|c| c.is_ascii_hexdigit())
        {
            return Err(tr(lang, "err.control_invalid_item"));
        }
        let is_folder = parts[0].starts_with("folder:");
        let is_marked = parts[0].starts_with("877D1C:");
        if is_folder && is_marked {
            return Err(tr(lang, "err.control_conflict_flag"));
        }
        let local_name = if is_folder || is_marked {
            &parts[0][7..]
        } else {
            parts[0]
        };
        if let Some(err) = validate_protocol_name(local_name, lang) {
            return Err(err);
        }
        validate_windows_local_name(local_name, lang)?;
        let is_office = !is_folder && is_office_file(local_name);
        let remote_name = if is_folder || is_office {
            local_name.to_string()
        } else {
            remove_extension(local_name)
        };
        if let Some(err) = validate_protocol_name(&remote_name, lang) {
            return Err(err);
        }
        let remote_dir = if is_marked {
            if let Some(err) = validate_remote_directory(&settings.decrypt_prefix, lang) {
                return Err(err);
            }
            let tail = settings
                .directory
                .split('/')
                .filter(|s| !s.is_empty())
                .next_back();
            match tail {
                Some(t) => format!("{}/{}", settings.decrypt_prefix.trim_end_matches('/'), t),
                None => settings.decrypt_prefix.trim_end_matches('/').to_string(),
            }
        } else {
            format!("{}/system_temp", settings.directory.trim_end_matches('/'))
        };
        let remote_path = format!("{remote_dir}/{remote_name}");
        if !remote_paths.insert(remote_path.clone()) {
            return Err(tr(lang, "err.control_duplicate_remote"));
        }
        entities.push(RemoteEntity {
            local_name: local_name.to_string(),
            remote_path,
            expected_md5: parts[1].to_string(),
            is_folder,
        });
    }
    Ok(entities)
}

fn commit_entities(
    prepared: &[PreparedEntity],
    receive_dir: &Path,
    policy: ReceiveConflictPolicy,
    control_ts: u64,
    lang: Language,
) -> Result<(Vec<String>, Vec<String>), String> {
    match policy {
        ReceiveConflictPolicy::BatchSubdir => {
            commit_batch_subdir(prepared, receive_dir, control_ts, lang)
                .map(|paths| (paths, Vec::new()))
        }
        ReceiveConflictPolicy::Overwrite => commit_overwrite(prepared, receive_dir, lang),
        ReceiveConflictPolicy::Rename => {
            commit_rename(prepared, receive_dir, lang).map(|paths| (paths, Vec::new()))
        }
    }
}

fn commit_batch_subdir(
    prepared: &[PreparedEntity],
    receive_dir: &Path,
    control_ts: u64,
    lang: Language,
) -> Result<Vec<String>, String> {
    let batch_dir = unique_batch_directory(receive_dir, control_ts, lang)?;
    fs::create_dir_all(&batch_dir).map_err(|e| e.to_string())?;
    let mut committed: Vec<PathBuf> = Vec::with_capacity(prepared.len());
    let outcome = (|| -> Result<Vec<String>, String> {
        for item in prepared {
            let dest = batch_dir.join(&item.local_name);
            fs::rename(&item.local_path, &dest).map_err(|e| e.to_string())?;
            committed.push(dest);
        }
        Ok(committed
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect())
    })();

    if outcome.is_err() {
        let _ = fs::remove_dir_all(&batch_dir);
    }
    outcome
}

fn commit_overwrite(
    prepared: &[PreparedEntity],
    receive_dir: &Path,
    lang: Language,
) -> Result<(Vec<String>, Vec<String>), String> {
    let mut placed: Vec<PathBuf> = Vec::with_capacity(prepared.len());
    let mut backups: Vec<(PathBuf, PathBuf)> = Vec::new();

    let outcome = (|| -> Result<Vec<String>, String> {
        for (idx, item) in prepared.iter().enumerate() {
            let dest = receive_dir.join(&item.local_name);
            if fs::symlink_metadata(&dest).is_ok() {
                let backup = receive_dir.join(format!(
                    "{REPLACE_BACKUP_PREFIX}{}-{idx}",
                    Uuid::new_v4().simple()
                ));
                if let Err(err) = fs::rename(&dest, &backup) {
                    return Err(tr_fmt(
                        lang,
                        "err.overwrite_occupied",
                        &[&item.local_name, &err.to_string()],
                    ));
                }
                backups.push((dest.clone(), backup));
            }
            if let Err(err) = fs::rename(&item.local_path, &dest) {
                return Err(tr_fmt(
                    lang,
                    "err.overwrite_occupied",
                    &[&item.local_name, &err.to_string()],
                ));
            }
            placed.push(dest);
        }
        Ok(placed
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect())
    })();

    match outcome {
        Ok(paths) => {
            let mut warnings = Vec::new();
            for (_dest, backup) in backups {
                if let Err(err) = remove_path_any(&backup) {
                    warnings.push(tr_fmt(
                        lang,
                        "log.overwrite_cleanup_deferred",
                        &[&backup.to_string_lossy(), &err.to_string()],
                    ));
                }
            }
            Ok((paths, warnings))
        }
        Err(err) => {
            // Roll back newly moved items and restore every moved-aside backup cleanly.
            for path in placed.iter().rev() {
                let _ = remove_path_any(path);
            }
            for (dest, backup) in backups.iter().rev() {
                if fs::symlink_metadata(backup).is_ok() && fs::symlink_metadata(dest).is_err() {
                    let _ = fs::rename(backup, dest);
                }
            }
            Err(err)
        }
    }
}

fn commit_rename(
    prepared: &[PreparedEntity],
    receive_dir: &Path,
    lang: Language,
) -> Result<Vec<String>, String> {
    let mut committed: Vec<PathBuf> = Vec::with_capacity(prepared.len());
    let outcome = (|| -> Result<Vec<String>, String> {
        for item in prepared {
            let dest = unique_destination(receive_dir, &item.local_name, item.is_folder, lang)?;
            fs::rename(&item.local_path, &dest).map_err(|e| e.to_string())?;
            committed.push(dest);
        }
        Ok(committed
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect())
    })();

    if outcome.is_err() {
        for path in committed.iter().rev() {
            let _ = remove_path_any(path);
        }
    }
    outcome
}

fn remove_path_any(path: &Path) -> std::io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn cleanup_stale_replace_backups(receive_dir: &Path) {
    let Ok(entries) = fs::read_dir(receive_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(REPLACE_BACKUP_PREFIX) {
            let _ = remove_path_any(&entry.path());
        }
    }
}

fn unique_batch_directory(
    root: &Path,
    control_ts: u64,
    lang: Language,
) -> Result<PathBuf, String> {
    let base = format_batch_folder_name(control_ts);
    for idx in 0..10_000usize {
        let candidate_name = if idx == 0 {
            base.clone()
        } else {
            format!("{base}-{idx}")
        };
        let candidate = root.join(candidate_name);
        if fs::symlink_metadata(&candidate).is_err() {
            return Ok(candidate);
        }
    }
    Err(tr_fmt(lang, "err.too_many_duplicates", &[&base]))
}

fn format_batch_folder_name(control_ts: u64) -> String {
    let dt = if control_ts >= 1_000_000_000_000 {
        // Millisecond epoch timestamp (macOS / protocol format)
        Local.timestamp_millis_opt(control_ts as i64).single()
    } else if control_ts > 0 {
        // Second epoch timestamp (Windows format)
        Local.timestamp_opt(control_ts as i64, 0).single()
    } else {
        None
    };
    dt.unwrap_or_else(Local::now)
        .format("%Y%m%d-%H%M%S")
        .to_string()
}

fn unique_destination(
    root: &Path,
    name: &str,
    is_folder: bool,
    lang: Language,
) -> Result<PathBuf, String> {
    let (stem, ext) = if is_folder {
        (name, "")
    } else {
        match name.rfind('.') {
            Some(pos) if pos > 0 => (&name[..pos], &name[pos..]),
            _ => (name, ""),
        }
    };
    for idx in 0..10_000usize {
        let candidate_name = if idx == 0 {
            format!("{stem}{ext}")
        } else {
            format!("{stem} ({idx}){ext}")
        };
        let candidate = root.join(candidate_name);
        if fs::symlink_metadata(&candidate).is_err() {
            return Ok(candidate);
        }
    }
    Err(tr_fmt(lang, "err.too_many_duplicates", &[name]))
}

fn cleanup_one(
    state: &mut ReceiveState,
    client: &mut FtpClient,
    control_name: &str,
    lang: Language,
) -> Vec<String> {
    let Some(paths) = state.pending_cleanup.get(control_name).cloned() else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    for path in paths {
        if let Err(err) = client.delete_file(&path, lang) {
            warnings.push(format!("{path}: {err}"));
        }
    }
    if warnings.is_empty() {
        state.pending_cleanup.remove(control_name);
    }
    warnings
}

fn endpoint_key(settings: &AppSettings) -> String {
    format!(
        "{}:{}|{}|{}",
        settings.host.trim().to_ascii_lowercase(),
        settings.port,
        settings.username,
        settings.directory.trim_end_matches('/')
    )
}

fn remote_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn is_control_file(name: &str, prefix: &str) -> bool {
    let expected = format!("{prefix}.");
    if let Some(rest) = name.strip_prefix(&expected) {
        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
    } else {
        false
    }
}

fn parse_timestamp(name: &str, prefix: &str) -> u64 {
    name.strip_prefix(&format!("{prefix}."))
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn commit_overwrite_rolls_back_and_restores_backups_on_failure() {
        let dir = tempdir().unwrap();
        let receive_dir = dir.path().join("receive");
        let staging_dir = dir.path().join("staging");
        fs::create_dir_all(&receive_dir).unwrap();
        fs::create_dir_all(&staging_dir).unwrap();

        // Existing target files before overwrite
        fs::write(receive_dir.join("a.txt"), "old-a").unwrap();
        fs::write(receive_dir.join("b.txt"), "old-b").unwrap();

        // Item 1 is valid, Item 2 points to a missing staged path so placing Item 2 fails
        let staged_a = staging_dir.join("a.txt");
        fs::write(&staged_a, "new-a").unwrap();
        let missing_b = staging_dir.join("missing-b.txt");

        let prepared = vec![
            PreparedEntity {
                local_name: "a.txt".to_string(),
                local_path: staged_a,
                is_folder: false,
            },
            PreparedEntity {
                local_name: "b.txt".to_string(),
                local_path: missing_b,
                is_folder: false,
            },
        ];

        let err = commit_overwrite(&prepared, &receive_dir, Language::ZhHans).unwrap_err();
        assert!(err.contains("b.txt"));
        assert!(err.contains("远端文件已保留"));

        // Both original files must be restored intact, with zero leftover backup entries
        assert_eq!(fs::read_to_string(receive_dir.join("a.txt")).unwrap(), "old-a");
        assert_eq!(fs::read_to_string(receive_dir.join("b.txt")).unwrap(), "old-b");
        for entry in fs::read_dir(&receive_dir).unwrap().flatten() {
            assert!(!entry
                .file_name()
                .to_string_lossy()
                .starts_with(REPLACE_BACKUP_PREFIX));
        }
    }

    #[test]
    fn legacy_settings_json_defaults_to_batch_subdir() {
        let legacy_json = r#"{
            "host": "10.10.18.5",
            "port": 21,
            "username": "user",
            "directory": "/share",
            "networkMode": "internal"
        }"#;
        let parsed: AppSettings = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(
            parsed.receive_conflict_policy,
            ReceiveConflictPolicy::BatchSubdir
        );
    }
}
