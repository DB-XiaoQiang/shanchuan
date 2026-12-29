use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeZone, Timelike, Utc};
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{DerSignature, VerifyingKey};
use p256::pkcs8::DecodePublicKey;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zip::ZipArchive;

use crate::ftp_client::{FtpClient, FtpConfig};
use crate::i18n::{tr, tr_fmt, Language};
use crate::models::{AppSettings, TransportMode};
use crate::network_policy::{require_receive, require_upload};
#[cfg(feature = "relay-client")]
use crate::relay_client::RelayUploadClient;
use crate::transfer::{validate_credentials, validate_transfer_credentials};

pub const DEFAULT_PUBLIC_KEY_PEM: &str = include_str!("../resources/update-public-key.pem");
pub const MANIFEST_NAME: &str = "update-manifest.json";
pub const SIGNATURE_NAME: &str = "update-manifest.sig";
pub const RUST_ASSET_KIND: &str = "rust-zip";
pub const RUST_EXECUTABLE_NAME: &str = "Shanchuan.exe";
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;
pub const MAX_SIGNATURE_BYTES: usize = 256;
pub const MAX_ASSET_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_RELEASE_NOTES_BYTES: usize = 64 * 1024;
pub const MAX_LIST_ENTRIES: usize = 4096;
pub const UPDATE_REPO: &str = "DB-XiaoQiang/shanchuan";
const STAGED_NEW_PREFIX: &str = ".shanchuan-update-new-";
const STAGED_OLD_PREFIX: &str = ".shanchuan-update-old-";
const PROGRESS_THROTTLE: Duration = Duration::from_millis(100);
const AUTO_DIRECT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReleaseVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl ReleaseVersion {
    pub fn parse(value: &str, lang: Language) -> Result<Self, String> {
        let parts: Vec<&str> = value.split('.').collect();
        if parts.len() != 3 {
            return Err(tr(lang, "err.update_invalid_version"));
        }
        let mut nums = [0u32; 3];
        for (i, part) in parts.iter().enumerate() {
            if part.is_empty()
                || !part.bytes().all(|b| b.is_ascii_digit())
                || (part.len() > 1 && part.starts_with('0'))
            {
                return Err(tr(lang, "err.update_invalid_version"));
            }
            let n = part
                .parse::<u32>()
                .map_err(|_| tr(lang, "err.update_invalid_version"))?;
            if n > 999_999 {
                return Err(tr(lang, "err.update_invalid_version"));
            }
            nums[i] = n;
        }
        Ok(Self {
            major: nums[0],
            minor: nums[1],
            patch: nums[2],
        })
    }

    pub fn is_valid(value: &str) -> bool {
        Self::parse(value, Language::En).is_ok()
    }
}

impl fmt::Display for ReleaseVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAsset {
    pub platform: String,
    pub arch: String,
    pub kind: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateManifest {
    pub schema_version: u32,
    pub product: String,
    pub channel: String,
    pub version: String,
    pub release_notes: String,
    pub assets: Vec<UpdateAsset>,
}

impl UpdateManifest {
    pub fn rust_windows_asset(&self) -> Option<&UpdateAsset> {
        self.assets
            .iter()
            .find(|a| a.platform == "windows" && a.arch == "x64" && a.kind == RUST_ASSET_KIND)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateSource {
    InternalFtp { batch_dir: String },
    ExternalGitHub { download_url: String },
}

#[derive(Debug, Clone)]
pub struct DiscoveredRustUpdate {
    pub manifest: UpdateManifest,
    pub asset: UpdateAsset,
    pub manifest_bytes: Vec<u8>,
    pub signature_bytes: Vec<u8>,
    pub manifest_hash: String,
    pub source: UpdateSource,
}

#[derive(Debug, Clone)]
pub struct VerifiedRustUpdate {
    pub manifest: UpdateManifest,
    pub asset: UpdateAsset,
    pub cache_dir: PathBuf,
    pub manifest_hash: String,
}

#[derive(Debug, Clone)]
pub struct UpdateDownloadProgress {
    pub version: String,
    pub asset_name: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub is_verifying: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    #[serde(default)]
    pub last_checked_at: Option<DateTime<Local>>,
    #[serde(default)]
    pub last_successful_window: Option<String>,
    #[serde(default)]
    pub check_failures: u32,
    #[serde(default)]
    pub next_check_attempt_utc: Option<DateTime<Utc>>,
    #[serde(default)]
    pub relay_failures: u32,
    #[serde(default)]
    pub next_relay_attempt_utc: Option<DateTime<Utc>>,
    #[serde(default)]
    pub highest_seen_version: Option<String>,
    #[serde(default)]
    pub candidate_version: Option<String>,
    #[serde(default)]
    pub candidate_manifest_hash: Option<String>,
    #[serde(default)]
    pub skipped_version: Option<String>,
    #[serde(default)]
    pub relayed_keys: Vec<String>,
}

impl UpdateState {
    /// Returns the daily 01:00 local-time check window identifier (matching macOS & C# schedule).
    pub fn window_key(now: DateTime<Local>) -> String {
        let today_one = now
            .date_naive()
            .and_hms_opt(1, 0, 0)
            .and_then(|naive| Local.from_local_datetime(&naive).earliest())
            .unwrap_or(now);
        let window = if now.hour() >= 1 {
            today_one
        } else {
            today_one - chrono::Duration::days(1)
        };
        window.format("%Y-%m-%dT%H:%M").to_string()
    }

    pub fn backoff_duration(failures: u32) -> chrono::Duration {
        let mins = match failures {
            0 | 1 => 1,
            2 => 5,
            3 => 15,
            _ => 60,
        };
        chrono::Duration::minutes(mins)
    }

    pub fn is_external_check_due(&self, now_local: DateTime<Local>, now_utc: DateTime<Utc>) -> bool {
        if let Some(retry_at) = self.next_check_attempt_utc {
            return now_utc >= retry_at;
        }
        let key = Self::window_key(now_local);
        self.last_successful_window.as_deref() != Some(key.as_str())
    }

    pub fn record_check_success(&mut self, now_local: DateTime<Local>, mark_window: bool) {
        self.last_checked_at = Some(now_local);
        if mark_window {
            self.last_successful_window = Some(Self::window_key(now_local));
        }
        self.check_failures = 0;
        self.next_check_attempt_utc = None;
    }

    pub fn record_check_failure(&mut self, now_local: DateTime<Local>, now_utc: DateTime<Utc>) {
        self.last_checked_at = Some(now_local);
        self.check_failures = self.check_failures.saturating_add(1).min(4);
        self.next_check_attempt_utc = Some(now_utc + Self::backoff_duration(self.check_failures));
    }
}

/// Cryptographic ECDSA P-256 SHA-256 verifier for Shanchuan signed release manifests.
#[derive(Debug, Clone)]
pub struct UpdateManifestVerifier {
    key: VerifyingKey,
}

impl UpdateManifestVerifier {
    pub fn default_embedded(lang: Language) -> Result<Self, String> {
        Self::from_pem(DEFAULT_PUBLIC_KEY_PEM, lang)
    }

    pub fn from_pem(pem: &str, lang: Language) -> Result<Self, String> {
        let key = VerifyingKey::from_public_key_pem(pem)
            .map_err(|_| tr(lang, "err.update_invalid_public_key"))?;
        Ok(Self { key })
    }

    /// Verifies DER ECDSA P-256 signature BEFORE trusting any manifest field,
    /// rejects duplicate JSON keys, and validates schema/product/channel/assets.
    pub fn verify(
        &self,
        manifest_bytes: &[u8],
        signature_bytes: &[u8],
        expected_channel: &str,
        lang: Language,
    ) -> Result<UpdateManifest, String> {
        if manifest_bytes.is_empty()
            || manifest_bytes.len() > MAX_MANIFEST_BYTES
            || signature_bytes.is_empty()
            || signature_bytes.len() > MAX_SIGNATURE_BYTES
        {
            return Err(tr(lang, "err.update_manifest_size"));
        }

        let signature = DerSignature::from_bytes(signature_bytes)
            .map_err(|_| tr(lang, "err.update_bad_signature"))?;
        self.key
            .verify(manifest_bytes, &signature)
            .map_err(|_| tr(lang, "err.update_bad_signature"))?;

        reject_duplicate_json_keys(manifest_bytes, lang)?;

        let manifest: UpdateManifest = serde_json::from_slice(manifest_bytes)
            .map_err(|_| tr(lang, "err.update_manifest_invalid"))?;

        if (expected_channel != "stable" && expected_channel != "test")
            || manifest.schema_version != 1
            || manifest.product != "Shanchuan"
            || manifest.channel != expected_channel
            || manifest.assets.is_empty()
            || manifest.assets.len() > 32
            || manifest.release_notes.len() > MAX_RELEASE_NOTES_BYTES
        {
            return Err(tr(lang, "err.update_manifest_mismatch"));
        }
        ReleaseVersion::parse(&manifest.version, lang)?;

        let mut seen_names: HashSet<String> = HashSet::new();
        let mut seen_kinds: HashSet<String> = HashSet::new();
        for asset in &manifest.assets {
            let supported = (asset.platform == "windows"
                && asset.arch == "x64"
                && matches!(
                    asset.kind.as_str(),
                    "velopack-full" | "velopack-feed" | "setup" | "portable" | "rust-zip"
                ))
                || (asset.platform == "macos"
                    && asset.arch == "arm64"
                    && matches!(asset.kind.as_str(), "sparkle-zip" | "dmg" | "appcast"));
            if !supported
                || !is_safe_asset_name(&asset.name)
                || asset.size == 0
                || asset.size > MAX_ASSET_BYTES
                || !is_valid_sha256_hex(&asset.sha256)
                || !seen_names.insert(asset.name.to_ascii_lowercase())
                || !seen_kinds.insert(format!("{}/{}/{}", asset.platform, asset.arch, asset.kind))
            {
                return Err(tr(lang, "err.update_asset_invalid"));
            }
        }

        Ok(manifest)
    }
}

pub fn is_safe_asset_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 180 || name == "." || name == ".." {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

pub fn is_batch_id(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn sha256_bytes_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_lower(&hasher.finalize())
}

pub fn verify_asset_file(
    path: &Path,
    asset: &UpdateAsset,
    cancel: &AtomicBool,
    lang: Language,
) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|_| tr_fmt(lang, "err.update_asset_size", &[&asset.name]))?;
    if !meta.file_type().is_file() || meta.len() != asset.size {
        return Err(tr_fmt(lang, "err.update_asset_size", &[&asset.name]));
    }
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(tr(lang, "err.cancelled"));
        }
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hasher.finalize();
    let expected = decode_hex_32(&asset.sha256)
        .ok_or_else(|| tr_fmt(lang, "err.update_asset_hash", &[&asset.name]))?;
    if !constant_time_eq(&actual, &expected) {
        return Err(tr_fmt(lang, "err.update_asset_hash", &[&asset.name]));
    }
    Ok(())
}

/// Validates that a Rust update ZIP contains no traversal/symlinks/duplicates and
/// has a non-empty `Shanchuan.exe` with valid Windows PE `MZ` header.
pub fn verify_rust_zip_executable(
    zip_path: &Path,
    cancel: &AtomicBool,
    lang: Language,
) -> Result<(), String> {
    let file = File::open(zip_path).map_err(|e| e.to_string())?;
    let mut archive = ZipArchive::new(file).map_err(|_| tr(lang, "err.update_zip_invalid"))?;
    let mut seen: HashSet<String> = HashSet::new();
    let mut exe_index: Option<usize> = None;

    for idx in 0..archive.len() {
        if cancel.load(Ordering::Relaxed) {
            return Err(tr(lang, "err.cancelled"));
        }
        let entry = archive
            .by_index(idx)
            .map_err(|_| tr(lang, "err.update_zip_invalid"))?;
        let raw_name = entry.name().to_string();
        if entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|mode| (mode & 0o170000) == 0o120000)
        {
            return Err(tr(lang, "err.zip_symlink"));
        }
        let normalized = raw_name.replace('\\', "/");
        if normalized.starts_with('/')
            || normalized.contains('\0')
            || normalized.split('/').any(|s| s == "..")
        {
            return Err(tr(lang, "err.update_zip_invalid"));
        }
        let key = normalized.trim_end_matches('/').to_ascii_lowercase();
        if !key.is_empty() && !seen.insert(key.clone()) {
            return Err(tr(lang, "err.zip_duplicate"));
        }
        if !entry.is_dir() && key == RUST_EXECUTABLE_NAME.to_ascii_lowercase() {
            if entry.size() < 2 || entry.size() > MAX_ASSET_BYTES {
                return Err(tr(lang, "err.update_zip_missing_exe"));
            }
            exe_index = Some(idx);
        }
    }

    let Some(idx) = exe_index else {
        return Err(tr(lang, "err.update_zip_missing_exe"));
    };
    let mut exe_entry = archive
        .by_index(idx)
        .map_err(|_| tr(lang, "err.update_zip_invalid"))?;
    let mut magic = [0u8; 2];
    exe_entry
        .read_exact(&mut magic)
        .map_err(|_| tr(lang, "err.update_zip_missing_exe"))?;
    if &magic != b"MZ" {
        return Err(tr(lang, "err.update_zip_missing_exe"));
    }
    Ok(())
}

/// Manages local verified update cache and persistent state under `<data_root>/Updates`.
#[derive(Debug, Clone)]
pub struct UpdateStore {
    root: PathBuf,
}

impl UpdateStore {
    pub fn new(data_root: &Path) -> Self {
        Self {
            root: data_root.join("Updates"),
        }
    }

    pub fn state_path(&self) -> PathBuf {
        self.root.join("update-state.json")
    }

    pub fn cache_dir(&self, version: &str, manifest_hash: &str) -> PathBuf {
        self.root.join("cache").join(version).join(manifest_hash)
    }

    pub fn load_state(&self) -> UpdateState {
        let path = self.state_path();
        if !path.exists() {
            return UpdateState::default();
        }
        fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save_state(&self, state: &UpdateState) -> Result<(), String> {
        fs::create_dir_all(&self.root).map_err(|e| e.to_string())?;
        let path = self.state_path();
        let tmp = self
            .root
            .join(format!("update-state.{}.tmp", Uuid::new_v4().simple()));
        let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
        fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
        if let Err(err) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&path);
            fs::rename(&tmp, &path).map_err(|_| err.to_string())?;
        }
        Ok(())
    }

    pub fn set_skipped_version(&self, version: Option<String>) -> Result<(), String> {
        let mut state = self.load_state();
        state.skipped_version = version;
        self.save_state(&state)
    }

    /// Loads and re-verifies a cached update candidate if newer than `current_version`
    /// and not older than `state.highest_seen_version`.
    pub fn load_verified_candidate(
        &self,
        current_version: &str,
        verifier: &UpdateManifestVerifier,
        cancel: &AtomicBool,
        lang: Language,
    ) -> Result<Option<VerifiedRustUpdate>, String> {
        let state = self.load_state();
        let (Some(version), Some(hash)) = (state.candidate_version, state.candidate_manifest_hash)
        else {
            return Ok(None);
        };
        let current = ReleaseVersion::parse(current_version, lang)?;
        let candidate_ver = ReleaseVersion::parse(&version, lang)?;
        if candidate_ver <= current {
            return Ok(None);
        }
        if let Some(highest) = state.highest_seen_version.as_deref() {
            if let Ok(hv) = ReleaseVersion::parse(highest, lang) {
                if candidate_ver < hv {
                    return Ok(None);
                }
            }
        }
        let dir = self.cache_dir(&version, &hash);
        let verified = load_and_verify_cache_dir(&dir, verifier, cancel, lang)?;
        if verified.manifest.version != version || verified.manifest_hash != hash {
            return Err(tr(lang, "err.update_manifest_mismatch"));
        }
        Ok(Some(verified))
    }

    /// Imports a verified manifest/signature + downloaded ZIP staging file into the immutable cache.
    pub fn commit_verified_bundle(
        &self,
        manifest_bytes: &[u8],
        signature_bytes: &[u8],
        staged_zip: &Path,
        verifier: &UpdateManifestVerifier,
        cancel: &AtomicBool,
        lang: Language,
    ) -> Result<VerifiedRustUpdate, String> {
        let manifest = verifier.verify(manifest_bytes, signature_bytes, "stable", lang)?;
        let asset = manifest
            .rust_windows_asset()
            .cloned()
            .ok_or_else(|| tr(lang, "err.update_missing_rust_asset"))?;
        verify_asset_file(staged_zip, &asset, cancel, lang)?;
        verify_rust_zip_executable(staged_zip, cancel, lang)?;

        let manifest_hash = sha256_bytes_hex(manifest_bytes);
        let dest_dir = self.cache_dir(&manifest.version, &manifest_hash);
        if dest_dir.exists() {
            if let Ok(existing) = load_and_verify_cache_dir(&dest_dir, verifier, cancel, lang) {
                return Ok(existing);
            }
            let _ = fs::remove_dir_all(&dest_dir);
        }

        let cache_parent = dest_dir
            .parent()
            .ok_or_else(|| "invalid cache path".to_string())?;
        fs::create_dir_all(cache_parent).map_err(|e| e.to_string())?;
        let tmp_dir = cache_parent.join(format!(".tmp-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&tmp_dir).map_err(|e| e.to_string())?;

        let outcome = (|| -> Result<(), String> {
            fs::write(tmp_dir.join(MANIFEST_NAME), manifest_bytes).map_err(|e| e.to_string())?;
            fs::write(tmp_dir.join(SIGNATURE_NAME), signature_bytes).map_err(|e| e.to_string())?;
            let zip_dest = tmp_dir.join(&asset.name);
            if fs::rename(staged_zip, &zip_dest).is_err() {
                fs::copy(staged_zip, &zip_dest).map_err(|e| e.to_string())?;
                let _ = fs::remove_file(staged_zip);
            }
            fs::rename(&tmp_dir, &dest_dir).map_err(|e| e.to_string())?;
            Ok(())
        })();

        if outcome.is_err() {
            let _ = fs::remove_dir_all(&tmp_dir);
        }
        outcome?;

        Ok(VerifiedRustUpdate {
            manifest,
            asset,
            cache_dir: dest_dir,
            manifest_hash,
        })
    }
}

pub fn load_and_verify_cache_dir(
    dir: &Path,
    verifier: &UpdateManifestVerifier,
    cancel: &AtomicBool,
    lang: Language,
) -> Result<VerifiedRustUpdate, String> {
    let manifest_bytes = fs::read(dir.join(MANIFEST_NAME))
        .map_err(|_| tr(lang, "err.update_cache_corrupt"))?;
    let signature_bytes = fs::read(dir.join(SIGNATURE_NAME))
        .map_err(|_| tr(lang, "err.update_cache_corrupt"))?;
    let manifest = verifier.verify(&manifest_bytes, &signature_bytes, "stable", lang)?;
    let asset = manifest
        .rust_windows_asset()
        .cloned()
        .ok_or_else(|| tr(lang, "err.update_missing_rust_asset"))?;
    let zip_path = dir.join(&asset.name);
    verify_asset_file(&zip_path, &asset, cancel, lang)?;
    verify_rust_zip_executable(&zip_path, cancel, lang)?;
    let manifest_hash = sha256_bytes_hex(&manifest_bytes);
    Ok(VerifiedRustUpdate {
        manifest,
        asset,
        cache_dir: dir.to_path_buf(),
        manifest_hash,
    })
}

pub fn ftp_update_root(settings: &AppSettings) -> String {
    format!(
        "{}/shanchuan_updates/stable/win-rust-x64",
        settings.directory.trim_end_matches('/')
    )
}

/// Internal mode ONLY: read-only check & download of signed Windows Rust update packages from FTP.
/// Never connects to the internet and never deletes shared publisher files from FTP.
#[allow(clippy::too_many_arguments)]
pub fn receive_internal_update<F>(
    store: &UpdateStore,
    verifier: &UpdateManifestVerifier,
    current_version: &str,
    settings: &AppSettings,
    password: &str,
    cancel: &AtomicBool,
    lang: Language,
    mut on_progress: F,
) -> Result<Option<VerifiedRustUpdate>, String>
where
    F: FnMut(UpdateDownloadProgress),
{
    require_receive(settings, lang)?;
    validate_credentials(settings, password, lang)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(tr(lang, "err.cancelled"));
    }

    let current = ReleaseVersion::parse(current_version, lang)?;
    let mut state = store.load_state();
    let mut minimum = current;
    if let Some(highest) = state.highest_seen_version.as_deref() {
        if let Ok(hv) = ReleaseVersion::parse(highest, lang) {
            if hv > minimum {
                minimum = hv;
            }
        }
    }
    if let Some(cand) = state.candidate_version.as_deref() {
        if let Ok(cv) = ReleaseVersion::parse(cand, lang) {
            if cv > minimum {
                // Only skip versions <= candidate if the cached candidate is actually intact.
                if store
                    .load_verified_candidate(current_version, verifier, cancel, lang)
                    .ok()
                    .flatten()
                    .is_some()
                {
                    minimum = cv;
                }
            }
        }
    }

    let config = FtpConfig {
        host: settings.host.trim().to_string(),
        port: settings.port,
        username: settings.username.clone(),
        password: password.to_string(),
        connect_timeout: Duration::from_secs(15),
        io_timeout: Duration::from_secs(60),
        deadline: None,
    };
    let mut client = FtpClient::connect_with_cancel(&config, cancel, lang)?;
    let root = ftp_update_root(settings);

    let version_entries = list_child_names(&mut client, &root, lang)?;
    let mut versions: Vec<(ReleaseVersion, String)> = version_entries
        .into_iter()
        .filter_map(|name| {
            let parsed = ReleaseVersion::parse(&name, lang).ok()?;
            if parsed > minimum {
                Some((parsed, name))
            } else {
                None
            }
        })
        .collect();
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    versions.truncate(32);

    let staging_root = store
        .root
        .join(format!(".staging-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&staging_root).map_err(|e| e.to_string())?;

    let outcome = (|| -> Result<Option<VerifiedRustUpdate>, String> {
        let mut last_error: Option<String> = None;

        for (parsed_ver, version_name) in versions {
            if cancel.load(Ordering::Relaxed) {
                return Err(tr(lang, "err.cancelled"));
            }
            let version_path = format!("{root}/{version_name}");
            let batches: Vec<String> = list_child_names(&mut client, &version_path, lang)?
                .into_iter()
                .filter(|b| is_batch_id(b))
                .collect();

            for batch in batches {
                if cancel.load(Ordering::Relaxed) {
                    return Err(tr(lang, "err.cancelled"));
                }
                let batch_dir = format!("{version_path}/{batch}");
                let files = list_child_names(&mut client, &batch_dir, lang)?;
                if !files.iter().any(|f| f == MANIFEST_NAME)
                    || !files.iter().any(|f| f == SIGNATURE_NAME)
                {
                    // Incomplete batch (signature is uploaded last as commit barrier).
                    continue;
                }

                let attempt = (|| -> Result<VerifiedRustUpdate, String> {
                    let manifest_local = staging_root.join(format!("{batch}-{MANIFEST_NAME}"));
                    let sig_local = staging_root.join(format!("{batch}-{SIGNATURE_NAME}"));
                    client.download_file_bounded(
                        &format!("{batch_dir}/{MANIFEST_NAME}"),
                        &manifest_local,
                        MAX_MANIFEST_BYTES as u64,
                        cancel,
                        lang,
                        |_| {},
                    )?;
                    client.download_file_bounded(
                        &format!("{batch_dir}/{SIGNATURE_NAME}"),
                        &sig_local,
                        MAX_SIGNATURE_BYTES as u64,
                        cancel,
                        lang,
                        |_| {},
                    )?;
                    let manifest_bytes = fs::read(&manifest_local).map_err(|e| e.to_string())?;
                    let sig_bytes = fs::read(&sig_local).map_err(|e| e.to_string())?;
                    let manifest =
                        verifier.verify(&manifest_bytes, &sig_bytes, "stable", lang)?;
                    if manifest.version != version_name {
                        return Err(tr(lang, "err.update_dir_version_mismatch"));
                    }
                    if ReleaseVersion::parse(&manifest.version, lang)? <= minimum {
                        return Err(tr(lang, "err.update_downgrade_rejected"));
                    }
                    let asset = manifest
                        .rust_windows_asset()
                        .cloned()
                        .ok_or_else(|| tr(lang, "err.update_missing_rust_asset"))?;

                    let zip_local = staging_root.join(format!("{batch}-{}", asset.name));
                    let mut last_emit = Instant::now() - PROGRESS_THROTTLE;
                    on_progress(UpdateDownloadProgress {
                        version: manifest.version.clone(),
                        asset_name: asset.name.clone(),
                        downloaded_bytes: 0,
                        total_bytes: asset.size,
                        is_verifying: false,
                    });
                    client.download_file_bounded(
                        &format!("{batch_dir}/{}", asset.name),
                        &zip_local,
                        asset.size,
                        cancel,
                        lang,
                        |received| {
                            let is_edge = received == 0 || received >= asset.size;
                            if !is_edge && last_emit.elapsed() < PROGRESS_THROTTLE {
                                return;
                            }
                            last_emit = Instant::now();
                            on_progress(UpdateDownloadProgress {
                                version: manifest.version.clone(),
                                asset_name: asset.name.clone(),
                                downloaded_bytes: received.min(asset.size),
                                total_bytes: asset.size,
                                is_verifying: false,
                            });
                        },
                    )?;
                    on_progress(UpdateDownloadProgress {
                        version: manifest.version.clone(),
                        asset_name: asset.name.clone(),
                        downloaded_bytes: asset.size,
                        total_bytes: asset.size,
                        is_verifying: true,
                    });
                    store.commit_verified_bundle(
                        &manifest_bytes,
                        &sig_bytes,
                        &zip_local,
                        verifier,
                        cancel,
                        lang,
                    )
                })();

                match attempt {
                    Ok(verified) => {
                        state.candidate_version = Some(verified.manifest.version.clone());
                        state.candidate_manifest_hash = Some(verified.manifest_hash.clone());
                        let update_highest = state
                            .highest_seen_version
                            .as_deref()
                            .and_then(|s| ReleaseVersion::parse(s, lang).ok())
                            .is_none_or(|prev| parsed_ver > prev);
                        if update_highest {
                            state.highest_seen_version = Some(verified.manifest.version.clone());
                        }
                        state.record_check_success(Local::now(), false);
                        let _ = store.save_state(&state);
                        return Ok(Some(verified));
                    }
                    Err(err) => {
                        if cancel.load(Ordering::Relaxed) {
                            return Err(tr(lang, "err.cancelled"));
                        }
                        last_error = Some(err);
                    }
                }
            }
        }

        if let Some(err) = last_error {
            state.record_check_failure(Local::now(), Utc::now());
            let _ = store.save_state(&state);
            return Err(tr_fmt(lang, "err.update_internal_unavailable", &[&err]));
        }

        state.record_check_success(Local::now(), false);
        let _ = store.save_state(&state);
        Ok(None)
    })();

    client.quit();
    let _ = fs::remove_dir_all(&staging_root);
    outcome
}

/// Internal mode ONLY (stage 1): read-only discovery that fetches & verifies ONLY
/// `update-manifest.json` + `update-manifest.sig` so the GUI can display the green dot,
/// top banner, and release notes before downloading the ZIP upon user click.
#[allow(clippy::too_many_arguments)]
pub fn discover_internal_update(
    store: &UpdateStore,
    verifier: &UpdateManifestVerifier,
    current_version: &str,
    settings: &AppSettings,
    password: &str,
    cancel: &AtomicBool,
    lang: Language,
) -> Result<Option<DiscoveredRustUpdate>, String> {
    require_receive(settings, lang)?;
    validate_credentials(settings, password, lang)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(tr(lang, "err.cancelled"));
    }

    let current = ReleaseVersion::parse(current_version, lang)?;
    let mut state = store.load_state();
    let mut minimum = current;
    if let Some(highest) = state.highest_seen_version.as_deref() {
        if let Ok(hv) = ReleaseVersion::parse(highest, lang) {
            if hv > minimum {
                minimum = hv;
            }
        }
    }

    let config = FtpConfig {
        host: settings.host.trim().to_string(),
        port: settings.port,
        username: settings.username.clone(),
        password: password.to_string(),
        connect_timeout: Duration::from_secs(15),
        io_timeout: Duration::from_secs(60),
        deadline: None,
    };
    let mut client = FtpClient::connect_with_cancel(&config, cancel, lang)?;
    let root = ftp_update_root(settings);

    let version_entries = list_child_names(&mut client, &root, lang)?;
    let mut versions: Vec<(ReleaseVersion, String)> = version_entries
        .into_iter()
        .filter_map(|name| {
            let parsed = ReleaseVersion::parse(&name, lang).ok()?;
            if parsed > minimum {
                Some((parsed, name))
            } else {
                None
            }
        })
        .collect();
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    versions.truncate(32);

    let staging_root = store
        .root
        .join(format!(".discover-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&staging_root).map_err(|e| e.to_string())?;

    let outcome = (|| -> Result<Option<DiscoveredRustUpdate>, String> {
        let mut last_error: Option<String> = None;
        for (_parsed_ver, version_name) in versions {
            if cancel.load(Ordering::Relaxed) {
                return Err(tr(lang, "err.cancelled"));
            }
            let version_path = format!("{root}/{version_name}");
            let batches: Vec<String> = list_child_names(&mut client, &version_path, lang)?
                .into_iter()
                .filter(|b| is_batch_id(b))
                .collect();

            for batch in batches {
                if cancel.load(Ordering::Relaxed) {
                    return Err(tr(lang, "err.cancelled"));
                }
                let batch_dir = format!("{version_path}/{batch}");
                let files = list_child_names(&mut client, &batch_dir, lang)?;
                if !files.iter().any(|f| f == MANIFEST_NAME)
                    || !files.iter().any(|f| f == SIGNATURE_NAME)
                {
                    continue;
                }
                let attempt = (|| -> Result<DiscoveredRustUpdate, String> {
                    let manifest_local = staging_root.join(format!("{batch}-{MANIFEST_NAME}"));
                    let sig_local = staging_root.join(format!("{batch}-{SIGNATURE_NAME}"));
                    client.download_file_bounded(
                        &format!("{batch_dir}/{MANIFEST_NAME}"),
                        &manifest_local,
                        MAX_MANIFEST_BYTES as u64,
                        cancel,
                        lang,
                        |_| {},
                    )?;
                    client.download_file_bounded(
                        &format!("{batch_dir}/{SIGNATURE_NAME}"),
                        &sig_local,
                        MAX_SIGNATURE_BYTES as u64,
                        cancel,
                        lang,
                        |_| {},
                    )?;
                    let manifest_bytes = fs::read(&manifest_local).map_err(|e| e.to_string())?;
                    let sig_bytes = fs::read(&sig_local).map_err(|e| e.to_string())?;
                    let manifest =
                        verifier.verify(&manifest_bytes, &sig_bytes, "stable", lang)?;
                    if manifest.version != version_name {
                        return Err(tr(lang, "err.update_dir_version_mismatch"));
                    }
                    if ReleaseVersion::parse(&manifest.version, lang)? <= minimum {
                        return Err(tr(lang, "err.update_downgrade_rejected"));
                    }
                    let asset = manifest
                        .rust_windows_asset()
                        .cloned()
                        .ok_or_else(|| tr(lang, "err.update_missing_rust_asset"))?;
                    let manifest_hash = sha256_bytes_hex(&manifest_bytes);
                    Ok(DiscoveredRustUpdate {
                        manifest,
                        asset,
                        manifest_bytes,
                        signature_bytes: sig_bytes,
                        manifest_hash,
                        source: UpdateSource::InternalFtp { batch_dir },
                    })
                })();
                match attempt {
                    Ok(discovered) => {
                        state.record_check_success(Local::now(), false);
                        let _ = store.save_state(&state);
                        return Ok(Some(discovered));
                    }
                    Err(err) => {
                        if cancel.load(Ordering::Relaxed) {
                            return Err(tr(lang, "err.cancelled"));
                        }
                        last_error = Some(err);
                    }
                }
            }
        }
        if let Some(err) = last_error {
            state.record_check_failure(Local::now(), Utc::now());
            let _ = store.save_state(&state);
            return Err(tr_fmt(lang, "err.update_internal_unavailable", &[&err]));
        }
        state.record_check_success(Local::now(), false);
        let _ = store.save_state(&state);
        Ok(None)
    })();

    client.quit();
    let _ = fs::remove_dir_all(&staging_root);
    outcome
}

/// External mode ONLY (stage 1): checks GitHub Releases and verifies ONLY the signed manifest
/// without downloading the full ZIP until the user clicks "更新".
#[cfg(feature = "relay-client")]
#[allow(clippy::too_many_arguments)]
pub fn discover_external_github_update(
    store: &UpdateStore,
    verifier: &UpdateManifestVerifier,
    current_version: &str,
    settings: &AppSettings,
    cancel: &AtomicBool,
    lang: Language,
) -> Result<Option<DiscoveredRustUpdate>, String> {
    require_upload(settings, lang)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(tr(lang, "err.cancelled"));
    }

    let current = ReleaseVersion::parse(current_version, lang)?;
    let mut state = store.load_state();

    let agent = build_github_agent();
    let meta_url = format!("https://api.github.com/repos/{UPDATE_REPO}/releases/latest");
    let meta_resp = agent
        .get(&meta_url)
        .header("User-Agent", "Shanchuan-Updater")
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| tr_fmt(lang, "err.update_github_failed", &[&e.to_string()]))?;
    let status = meta_resp.status().as_u16();
    if status == 404 {
        state.record_check_success(Local::now(), true);
        let _ = store.save_state(&state);
        return Ok(None);
    }
    if status != 200 {
        state.record_check_failure(Local::now(), Utc::now());
        let _ = store.save_state(&state);
        return Err(tr_fmt(lang, "err.update_http_status", &[&status.to_string()]));
    }

    #[derive(Deserialize)]
    struct GitHubLatest {
        tag_name: String,
        draft: bool,
        prerelease: bool,
    }
    let meta_bytes = read_bounded_body(meta_resp, 2 * 1024 * 1024, cancel, lang)?;
    let meta: GitHubLatest = serde_json::from_slice(&meta_bytes)
        .map_err(|_| tr(lang, "err.update_manifest_invalid"))?;
    if meta.draft || meta.prerelease {
        return Err(tr(lang, "err.update_prerelease_rejected"));
    }
    let version_str = meta
        .tag_name
        .strip_prefix('v')
        .ok_or_else(|| tr(lang, "err.update_invalid_version"))?;
    let latest = ReleaseVersion::parse(version_str, lang)?;
    if latest < current {
        return Err(tr(lang, "err.update_downgrade_rejected"));
    }
    if let Some(highest) = state.highest_seen_version.as_deref() {
        if let Ok(hv) = ReleaseVersion::parse(highest, lang) {
            if latest < hv {
                return Err(tr(lang, "err.update_downgrade_rejected"));
            }
        }
    }

    let base_url = format!("https://github.com/{UPDATE_REPO}/releases/download/v{version_str}");
    let manifest_bytes = download_https_bytes(
        &agent,
        &format!("{base_url}/{MANIFEST_NAME}"),
        MAX_MANIFEST_BYTES,
        cancel,
        lang,
    )?;
    let sig_bytes = download_https_bytes(
        &agent,
        &format!("{base_url}/{SIGNATURE_NAME}"),
        MAX_SIGNATURE_BYTES,
        cancel,
        lang,
    )?;
    let manifest = verifier.verify(&manifest_bytes, &sig_bytes, "stable", lang)?;
    if manifest.version != version_str {
        return Err(tr(lang, "err.update_dir_version_mismatch"));
    }
    state.record_check_success(Local::now(), true);
    let _ = store.save_state(&state);

    if latest == current {
        return Ok(None);
    }
    let Some(asset) = manifest.rust_windows_asset().cloned() else {
        return Ok(None);
    };
    let manifest_hash = sha256_bytes_hex(&manifest_bytes);
    let download_url = format!("{base_url}/{}", asset.name);
    Ok(Some(DiscoveredRustUpdate {
        manifest,
        asset,
        manifest_bytes,
        signature_bytes: sig_bytes,
        manifest_hash,
        source: UpdateSource::ExternalGitHub { download_url },
    }))
}

/// Stage 2: downloads, verifies (SHA-256 + ZIP/PE + P-256 manifest), and caches a discovered update
/// with live progress updates when the user clicks "更新".
#[allow(clippy::too_many_arguments)]
pub fn download_discovered_update<F>(
    store: &UpdateStore,
    discovered: &DiscoveredRustUpdate,
    verifier: &UpdateManifestVerifier,
    settings: &AppSettings,
    password: &str,
    cancel: &AtomicBool,
    lang: Language,
    mut on_progress: F,
) -> Result<VerifiedRustUpdate, String>
where
    F: FnMut(UpdateDownloadProgress),
{
    if cancel.load(Ordering::Relaxed) {
        return Err(tr(lang, "err.cancelled"));
    }
    let cache_dir = store.cache_dir(&discovered.manifest.version, &discovered.manifest_hash);
    if let Ok(existing) = load_and_verify_cache_dir(&cache_dir, verifier, cancel, lang) {
        let mut state = store.load_state();
        state.candidate_version = Some(existing.manifest.version.clone());
        state.candidate_manifest_hash = Some(existing.manifest_hash.clone());
        state.highest_seen_version = Some(existing.manifest.version.clone());
        let _ = store.save_state(&state);
        return Ok(existing);
    }

    let staging_root = store
        .root
        .join(format!(".staging-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&staging_root).map_err(|e| e.to_string())?;
    let zip_local = staging_root.join(&discovered.asset.name);
    let total_size = discovered.asset.size;

    let outcome = (|| -> Result<VerifiedRustUpdate, String> {
        let mut last_emit = Instant::now() - PROGRESS_THROTTLE;
        on_progress(UpdateDownloadProgress {
            version: discovered.manifest.version.clone(),
            asset_name: discovered.asset.name.clone(),
            downloaded_bytes: 0,
            total_bytes: total_size,
            is_verifying: false,
        });

        match &discovered.source {
            UpdateSource::InternalFtp { batch_dir } => {
                require_receive(settings, lang)?;
                validate_credentials(settings, password, lang)?;
                let config = FtpConfig {
                    host: settings.host.trim().to_string(),
                    port: settings.port,
                    username: settings.username.clone(),
                    password: password.to_string(),
                    connect_timeout: Duration::from_secs(15),
                    io_timeout: Duration::from_secs(60),
                    deadline: None,
                };
                let mut client = FtpClient::connect_with_cancel(&config, cancel, lang)?;
                let res = client.download_file_bounded(
                    &format!("{batch_dir}/{}", discovered.asset.name),
                    &zip_local,
                    total_size,
                    cancel,
                    lang,
                    |received| {
                        let is_edge = received == 0 || received >= total_size;
                        if !is_edge && last_emit.elapsed() < PROGRESS_THROTTLE {
                            return;
                        }
                        last_emit = Instant::now();
                        on_progress(UpdateDownloadProgress {
                            version: discovered.manifest.version.clone(),
                            asset_name: discovered.asset.name.clone(),
                            downloaded_bytes: received.min(total_size),
                            total_bytes: total_size,
                            is_verifying: false,
                        });
                    },
                );
                client.quit();
                res?;
            }
            UpdateSource::ExternalGitHub { download_url } => {
                #[cfg(feature = "relay-client")]
                {
                    require_upload(settings, lang)?;
                    let agent = build_github_agent();
                    download_https_file(
                        &agent,
                        download_url,
                        &zip_local,
                        total_size,
                        cancel,
                        lang,
                        |received| {
                            let is_edge = received == 0 || received >= total_size;
                            if !is_edge && last_emit.elapsed() < PROGRESS_THROTTLE {
                                return;
                            }
                            last_emit = Instant::now();
                            on_progress(UpdateDownloadProgress {
                                version: discovered.manifest.version.clone(),
                                asset_name: discovered.asset.name.clone(),
                                downloaded_bytes: received.min(total_size),
                                total_bytes: total_size,
                                is_verifying: false,
                            });
                        },
                    )?;
                }
                #[cfg(not(feature = "relay-client"))]
                {
                    let _ = download_url;
                    return Err(tr(lang, "err.relay_unsupported"));
                }
            }
        }

        on_progress(UpdateDownloadProgress {
            version: discovered.manifest.version.clone(),
            asset_name: discovered.asset.name.clone(),
            downloaded_bytes: total_size,
            total_bytes: total_size,
            is_verifying: true,
        });
        store.commit_verified_bundle(
            &discovered.manifest_bytes,
            &discovered.signature_bytes,
            &zip_local,
            verifier,
            cancel,
            lang,
        )
    })();

    let _ = fs::remove_dir_all(&staging_root);
    let verified = outcome?;
    let mut state = store.load_state();
    state.candidate_version = Some(verified.manifest.version.clone());
    state.candidate_manifest_hash = Some(verified.manifest_hash.clone());
    if let Ok(parsed_ver) = ReleaseVersion::parse(&verified.manifest.version, lang) {
        let update_highest = state
            .highest_seen_version
            .as_deref()
            .and_then(|s| ReleaseVersion::parse(s, lang).ok())
            .is_none_or(|prev| parsed_ver > prev);
        if update_highest {
            state.highest_seen_version = Some(verified.manifest.version.clone());
        }
    }
    let _ = store.save_state(&state);
    Ok(verified)
}

/// External mode ONLY: checks GitHub Releases for a signed Windows Rust update,
/// verifies P-256 signature & SHA-256, and caches it locally.
#[cfg(feature = "relay-client")]
#[allow(clippy::too_many_arguments)]
pub fn check_external_github_update<F>(
    store: &UpdateStore,
    verifier: &UpdateManifestVerifier,
    current_version: &str,
    settings: &AppSettings,
    cancel: &AtomicBool,
    lang: Language,
    mut on_progress: F,
) -> Result<Option<VerifiedRustUpdate>, String>
where
    F: FnMut(UpdateDownloadProgress),
{
    require_upload(settings, lang)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(tr(lang, "err.cancelled"));
    }

    let current = ReleaseVersion::parse(current_version, lang)?;
    let mut state = store.load_state();

    let agent = build_github_agent();
    let meta_url = format!("https://api.github.com/repos/{UPDATE_REPO}/releases/latest");
    let meta_resp = agent
        .get(&meta_url)
        .header("User-Agent", "Shanchuan-Updater")
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| tr_fmt(lang, "err.update_github_failed", &[&e.to_string()]))?;
    let status = meta_resp.status().as_u16();
    if status == 404 {
        state.record_check_success(Local::now(), true);
        let _ = store.save_state(&state);
        return Ok(None);
    }
    if status != 200 {
        state.record_check_failure(Local::now(), Utc::now());
        let _ = store.save_state(&state);
        return Err(tr_fmt(lang, "err.update_http_status", &[&status.to_string()]));
    }

    #[derive(Deserialize)]
    struct GitHubLatest {
        tag_name: String,
        draft: bool,
        prerelease: bool,
    }
    let meta_bytes = read_bounded_body(meta_resp, 2 * 1024 * 1024, cancel, lang)?;
    let meta: GitHubLatest = serde_json::from_slice(&meta_bytes)
        .map_err(|_| tr(lang, "err.update_manifest_invalid"))?;
    if meta.draft || meta.prerelease {
        return Err(tr(lang, "err.update_prerelease_rejected"));
    }
    let version_str = meta
        .tag_name
        .strip_prefix('v')
        .ok_or_else(|| tr(lang, "err.update_invalid_version"))?;
    let latest = ReleaseVersion::parse(version_str, lang)?;
    if latest < current {
        return Err(tr(lang, "err.update_downgrade_rejected"));
    }
    if let Some(highest) = state.highest_seen_version.as_deref() {
        if let Ok(hv) = ReleaseVersion::parse(highest, lang) {
            if latest < hv {
                return Err(tr(lang, "err.update_downgrade_rejected"));
            }
        }
    }

    let base_url = format!("https://github.com/{UPDATE_REPO}/releases/download/v{version_str}");
    let manifest_bytes =
        download_https_bytes(&agent, &format!("{base_url}/{MANIFEST_NAME}"), MAX_MANIFEST_BYTES, cancel, lang)?;
    let sig_bytes =
        download_https_bytes(&agent, &format!("{base_url}/{SIGNATURE_NAME}"), MAX_SIGNATURE_BYTES, cancel, lang)?;
    let manifest = verifier.verify(&manifest_bytes, &sig_bytes, "stable", lang)?;
    if manifest.version != version_str {
        return Err(tr(lang, "err.update_dir_version_mismatch"));
    }
    let Some(asset) = manifest.rust_windows_asset().cloned() else {
        state.record_check_success(Local::now(), true);
        let _ = store.save_state(&state);
        return Ok(None);
    };

    let manifest_hash = sha256_bytes_hex(&manifest_bytes);
    let cache_dir = store.cache_dir(&manifest.version, &manifest_hash);
    if let Ok(existing) = load_and_verify_cache_dir(&cache_dir, verifier, cancel, lang) {
        state.candidate_version = Some(existing.manifest.version.clone());
        state.candidate_manifest_hash = Some(existing.manifest_hash.clone());
        state.highest_seen_version = Some(existing.manifest.version.clone());
        state.record_check_success(Local::now(), true);
        let _ = store.save_state(&state);
        return Ok(Some(existing));
    }

    let staging_root = store
        .root
        .join(format!(".staging-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&staging_root).map_err(|e| e.to_string())?;
    let zip_local = staging_root.join(&asset.name);

    let outcome = (|| -> Result<VerifiedRustUpdate, String> {
        let mut last_emit = Instant::now() - PROGRESS_THROTTLE;
        on_progress(UpdateDownloadProgress {
            version: manifest.version.clone(),
            asset_name: asset.name.clone(),
            downloaded_bytes: 0,
            total_bytes: asset.size,
            is_verifying: false,
        });
        download_https_file(
            &agent,
            &format!("{base_url}/{}", asset.name),
            &zip_local,
            asset.size,
            cancel,
            lang,
            |received| {
                let is_edge = received == 0 || received >= asset.size;
                if !is_edge && last_emit.elapsed() < PROGRESS_THROTTLE {
                    return;
                }
                last_emit = Instant::now();
                on_progress(UpdateDownloadProgress {
                    version: manifest.version.clone(),
                    asset_name: asset.name.clone(),
                    downloaded_bytes: received.min(asset.size),
                    total_bytes: asset.size,
                    is_verifying: false,
                });
            },
        )?;
        on_progress(UpdateDownloadProgress {
            version: manifest.version.clone(),
            asset_name: asset.name.clone(),
            downloaded_bytes: asset.size,
            total_bytes: asset.size,
            is_verifying: true,
        });
        store.commit_verified_bundle(
            &manifest_bytes,
            &sig_bytes,
            &zip_local,
            verifier,
            cancel,
            lang,
        )
    })();

    let _ = fs::remove_dir_all(&staging_root);
    let verified = outcome?;
    state.candidate_version = Some(verified.manifest.version.clone());
    state.candidate_manifest_hash = Some(verified.manifest_hash.clone());
    state.highest_seen_version = Some(verified.manifest.version.clone());
    state.record_check_success(Local::now(), true);
    let _ = store.save_state(&state);
    Ok(Some(verified))
}

/// External mode ONLY: relays a verified cached Windows Rust update bundle to FTP
/// (or via HTTPS Relay `109 -> 56 -> LAN FTP` when configured!), uploading `update-manifest.sig` LAST.
#[allow(clippy::too_many_arguments)]
pub fn relay_update_to_ftp(
    store: &UpdateStore,
    verified: &VerifiedRustUpdate,
    verifier: &UpdateManifestVerifier,
    settings: &AppSettings,
    ftp_password: &str,
    relay_token: &str,
    cancel: &AtomicBool,
    lang: Language,
) -> Result<bool, String> {
    require_upload(settings, lang)?;
    validate_transfer_credentials(settings, ftp_password, relay_token, lang)?;

    // Re-verify cached bundle right before publishing so tampered local files can never be relayed.
    let rechecked = load_and_verify_cache_dir(&verified.cache_dir, verifier, cancel, lang)?;
    let dedup_key = format!(
        "{}:{}",
        relay_endpoint_identity(settings),
        rechecked.manifest_hash
    );

    let mut state = store.load_state();
    if state.relayed_keys.iter().any(|k| k == &dedup_key) {
        return Ok(false);
    }

    let batch = Uuid::new_v4().simple().to_string();
    let remote_dir = format!(
        "{}/{}/{}",
        ftp_update_root(settings),
        rechecked.manifest.version,
        batch
    );

    // Upload order: asset zip -> manifest json -> manifest sig (LAST = atomic commit barrier).
    let files = [
        (rechecked.cache_dir.join(&rechecked.asset.name), rechecked.asset.name.clone()),
        (rechecked.cache_dir.join(MANIFEST_NAME), MANIFEST_NAME.to_string()),
        (rechecked.cache_dir.join(SIGNATURE_NAME), SIGNATURE_NAME.to_string()),
    ];

    let use_relay = match settings.transport_mode {
        TransportMode::Direct => false,
        TransportMode::Relay => true,
        TransportMode::Auto => {
            !FtpClient::probe_tcp(&settings.host, settings.port, AUTO_DIRECT_PROBE_TIMEOUT)
        }
    };

    if use_relay {
        #[cfg(feature = "relay-client")]
        {
            for (local_path, remote_name) in &files {
                RelayUploadClient::upload_file(
                    &settings.relay_endpoint,
                    relay_token,
                    local_path,
                    &remote_dir,
                    remote_name,
                    cancel,
                    lang,
                    |_, _| {},
                )?;
            }
        }
        #[cfg(not(feature = "relay-client"))]
        {
            return Err(tr(lang, "err.relay_unsupported"));
        }
    } else {
        let config = FtpConfig {
            host: settings.host.trim().to_string(),
            port: settings.port,
            username: settings.username.clone(),
            password: ftp_password.to_string(),
            connect_timeout: Duration::from_secs(15),
            io_timeout: Duration::from_secs(60),
            deadline: None,
        };
        let mut client = FtpClient::connect(&config, lang)?;
        for (local_path, remote_name) in &files {
            client.upload_file(local_path, &remote_dir, remote_name, cancel, lang, |_, _| {})?;
        }
        client.quit();
    }

    state.relayed_keys.push(dedup_key);
    if state.relayed_keys.len() > 128 {
        let start = state.relayed_keys.len() - 128;
        state.relayed_keys = state.relayed_keys.split_off(start);
    }
    state.relay_failures = 0;
    state.next_relay_attempt_utc = None;
    let _ = store.save_state(&state);
    Ok(true)
}

/// Re-verifies signature & SHA-256, extracts `Shanchuan.exe` into `current_exe`'s directory,
/// and atomically swaps it in place (safe on Windows NTFS even while running — zero cmd/PowerShell!).
/// Returns the renamed backup path of the previous executable (cleaned up on next startup).
pub fn apply_verified_update_to_exe(
    cache_dir: &Path,
    current_exe: &Path,
    current_version: &str,
    verifier: &UpdateManifestVerifier,
    lang: Language,
) -> Result<PathBuf, String> {
    let no_cancel = AtomicBool::new(false);
    let verified = load_and_verify_cache_dir(cache_dir, verifier, &no_cancel, lang)?;
    let current = ReleaseVersion::parse(current_version, lang)?;
    let target = ReleaseVersion::parse(&verified.manifest.version, lang)?;
    if target <= current {
        return Err(tr(lang, "err.update_downgrade_rejected"));
    }

    let exe_dir = current_exe
        .parent()
        .ok_or_else(|| tr(lang, "err.update_apply_failed"))?;
    let zip_path = verified.cache_dir.join(&verified.asset.name);
    let staged_new = exe_dir.join(format!("{STAGED_NEW_PREFIX}{}.exe", Uuid::new_v4().simple()));
    let old_backup = exe_dir.join(format!("{STAGED_OLD_PREFIX}{}.exe", Uuid::new_v4().simple()));

    extract_exe_from_zip(&zip_path, &staged_new, lang)?;

    // Two-phase atomic same-volume swap:
    // 1. Move running executable aside (permitted on Windows NTFS while running).
    if let Err(err) = fs::rename(current_exe, &old_backup) {
        let _ = fs::remove_file(&staged_new);
        return Err(tr_fmt(lang, "err.update_swap_failed", &[&err.to_string()]));
    }
    // 2. Move new verified executable into exact original path; roll back immediately on failure.
    if let Err(err) = fs::rename(&staged_new, current_exe) {
        let _ = fs::rename(&old_backup, current_exe);
        let _ = fs::remove_file(&staged_new);
        return Err(tr_fmt(lang, "err.update_swap_failed", &[&err.to_string()]));
    }

    Ok(old_backup)
}

/// Removes leftover `.shanchuan-update-old-*.exe` / `.shanchuan-update-new-*.exe` files
/// from the executable's directory after an updated process restarts.
pub fn cleanup_old_update_binaries(exe_dir: &Path) {
    let Ok(entries) = fs::read_dir(exe_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let lossy = name.to_string_lossy();
        if lossy.starts_with(STAGED_OLD_PREFIX) || lossy.starts_with(STAGED_NEW_PREFIX) {
            let path = entry.path();
            for attempt in 0..3 {
                if fs::remove_file(&path).is_ok() {
                    break;
                }
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
        }
    }
}

fn extract_exe_from_zip(zip_path: &Path, dest: &Path, lang: Language) -> Result<(), String> {
    let file = File::open(zip_path).map_err(|e| e.to_string())?;
    let mut archive = ZipArchive::new(file).map_err(|_| tr(lang, "err.update_zip_invalid"))?;
    for idx in 0..archive.len() {
        let mut entry = archive
            .by_index(idx)
            .map_err(|_| tr(lang, "err.update_zip_invalid"))?;
        let normalized = entry.name().replace('\\', "/");
        if !entry.is_dir() && normalized.eq_ignore_ascii_case(RUST_EXECUTABLE_NAME) {
            let mut out = File::options()
                .write(true)
                .create_new(true)
                .open(dest)
                .map_err(|e| e.to_string())?;
            let mut buf = vec![0u8; 64 * 1024];
            let mut first_two = [0u8; 2];
            let mut filled = 0usize;
            let write_outcome = (|| -> Result<(), String> {
                loop {
                    let n = entry.read(&mut buf).map_err(|e| e.to_string())?;
                    if n == 0 {
                        break;
                    }
                    if filled < 2 {
                        let take = (2 - filled).min(n);
                        first_two[filled..filled + take].copy_from_slice(&buf[..take]);
                        filled += take;
                    }
                    out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                }
                out.flush().map_err(|e| e.to_string())?;
                if filled < 2 || &first_two != b"MZ" {
                    return Err(tr(lang, "err.update_zip_missing_exe"));
                }
                Ok(())
            })();
            if write_outcome.is_err() {
                let _ = fs::remove_file(dest);
            }
            return write_outcome;
        }
    }
    Err(tr(lang, "err.update_zip_missing_exe"))
}

fn list_child_names(
    client: &mut FtpClient,
    remote_dir: &str,
    lang: Language,
) -> Result<Vec<String>, String> {
    let raw = client.nlst(remote_dir, lang)?;
    if raw.len() > MAX_LIST_ENTRIES {
        return Err(tr(lang, "err.update_list_too_large"));
    }
    let prefix = format!("{}/", remote_dir.trim_end_matches('/'));
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for item in raw {
        let child = item
            .strip_prefix(&prefix)
            .unwrap_or_else(|| item.rsplit('/').next().unwrap_or(&item));
        if is_safe_asset_name(child) && seen.insert(child.to_string()) {
            names.push(child.to_string());
        }
    }
    Ok(names)
}

fn relay_endpoint_identity(settings: &AppSettings) -> String {
    let desc = match settings.transport_mode {
        TransportMode::Relay => format!(
            "relay|{}|{}",
            settings.relay_endpoint.trim().trim_end_matches('/'),
            settings.directory.trim_end_matches('/')
        ),
        _ => format!(
            "{}:{}|{}|{}",
            settings.host.trim().to_ascii_lowercase(),
            settings.port,
            settings.username,
            settings.directory.trim_end_matches('/')
        ),
    };
    sha256_bytes_hex(desc.as_bytes())
}

#[cfg(feature = "relay-client")]
fn build_github_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .http_status_as_error(false)
        .max_redirects(5)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build()
        .new_agent()
}

#[cfg(feature = "relay-client")]
fn read_bounded_body(
    mut response: ureq::http::Response<ureq::Body>,
    max_bytes: usize,
    cancel: &AtomicBool,
    lang: Language,
) -> Result<Vec<u8>, String> {
    let mut reader = response.body_mut().as_reader();
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(tr(lang, "err.cancelled"));
        }
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > max_bytes {
            return Err(tr(lang, "err.update_size_exceeded"));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

#[cfg(feature = "relay-client")]
fn download_https_bytes(
    agent: &ureq::Agent,
    url: &str,
    max_bytes: usize,
    cancel: &AtomicBool,
    lang: Language,
) -> Result<Vec<u8>, String> {
    let resp = agent
        .get(url)
        .header("User-Agent", "Shanchuan-Updater")
        .call()
        .map_err(|e| tr_fmt(lang, "err.update_github_failed", &[&e.to_string()]))?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(tr_fmt(lang, "err.update_http_status", &[&status.to_string()]));
    }
    read_bounded_body(resp, max_bytes, cancel, lang)
}

#[cfg(feature = "relay-client")]
fn download_https_file<F>(
    agent: &ureq::Agent,
    url: &str,
    dest: &Path,
    max_bytes: u64,
    cancel: &AtomicBool,
    lang: Language,
    mut on_progress: F,
) -> Result<u64, String>
where
    F: FnMut(u64),
{
    let mut resp = agent
        .get(url)
        .header("User-Agent", "Shanchuan-Updater")
        .call()
        .map_err(|e| tr_fmt(lang, "err.update_github_failed", &[&e.to_string()]))?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(tr_fmt(lang, "err.update_http_status", &[&status.to_string()]));
    }
    let mut reader = resp.body_mut().as_reader();
    let mut out = File::create(dest).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(tr(lang, "err.cancelled"));
        }
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(tr(lang, "err.update_size_exceeded"));
        }
        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        on_progress(total);
    }
    out.flush().map_err(|e| e.to_string())?;
    Ok(total)
}

fn reject_duplicate_json_keys(bytes: &[u8], lang: Language) -> Result<(), String> {
    struct NoDupValue;
    impl<'de> Deserialize<'de> for NoDupValue {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct NoDupVisitor;
            impl<'de> Visitor<'de> for NoDupVisitor {
                type Value = NoDupValue;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    write!(f, "any JSON value without duplicate object keys")
                }
                fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> { Ok(NoDupValue) }
                fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> { Ok(NoDupValue) }
                fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> { Ok(NoDupValue) }
                fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> { Ok(NoDupValue) }
                fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> { Ok(NoDupValue) }
                fn visit_unit<E>(self) -> Result<Self::Value, E> { Ok(NoDupValue) }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<NoDupValue>()?.is_some() {}
                    Ok(NoDupValue)
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut keys = HashSet::new();
                    while let Some(key) = map.next_key::<String>()? {
                        if !keys.insert(key) {
                            return Err(de::Error::custom("duplicate JSON property"));
                        }
                        let _ = map.next_value::<NoDupValue>()?;
                    }
                    Ok(NoDupValue)
                }
            }
            deserializer.deserialize_any(NoDupVisitor)
        }
    }

    serde_json::from_slice::<NoDupValue>(bytes)
        .map(|_| ())
        .map_err(|_| tr(lang, "err.update_manifest_invalid"))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
