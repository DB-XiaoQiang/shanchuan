use std::path::Path;

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::exclusions::DirectoryExclusions;
use crate::i18n::{tr, tr_fmt, Language};
use crate::network_policy::validate_receive_directory;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum NetworkMode {
    #[default]
    Unconfigured,
    Internal,
    External,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ReceiveConflictPolicy {
    /// Save each received batch into its own timestamp subdirectory with exact original filenames.
    #[default]
    BatchSubdir,
    /// Atomically replace existing files/folders in the receive root; abort & retain remote files if locked.
    Overwrite,
    /// Legacy auto-rename (`name (1).ext`) without overwriting.
    Rename,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum TransportMode {
    /// Direct FTP connection to the configured server (default).
    #[default]
    Direct,
    /// Prefer direct FTP; automatically switch to HTTPS relay if direct TCP probe is unreachable.
    Auto,
    /// Always send through HTTPS relay (e.g. from home via 109 -> 56 -> LAN FTP).
    Relay,
}

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;
const MOD_VALID_MASK: u32 = MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShortcutBinding {
    pub virtual_key: u32,
    pub modifiers: u32,
}

impl ShortcutBinding {
    pub fn new(virtual_key: u32, modifiers: u32) -> Self {
        Self {
            virtual_key,
            modifiers,
        }
    }

    pub fn display_name(&self, lang: Language) -> String {
        let mut parts = Vec::new();
        if (self.modifiers & MOD_CONTROL) != 0 {
            parts.push("Ctrl".to_string());
        }
        if (self.modifiers & MOD_ALT) != 0 {
            parts.push("Alt".to_string());
        }
        if (self.modifiers & MOD_SHIFT) != 0 {
            parts.push("Shift".to_string());
        }
        if (self.modifiers & MOD_WIN) != 0 {
            parts.push("Win".to_string());
        }
        parts.push(key_name(self.virtual_key, lang));
        parts.join(" + ")
    }

    pub fn validate(&self, lang: Language) -> Option<String> {
        if !(0x08..=0xFE).contains(&self.virtual_key) {
            return Some(tr(lang, "err.shortcut_invalid_key"));
        }
        if self.modifiers == 0 || self.modifiers == MOD_SHIFT {
            return Some(tr(lang, "err.shortcut_need_modifier"));
        }
        if (self.modifiers & !MOD_VALID_MASK) != 0 {
            return Some(tr(lang, "err.shortcut_invalid_modifier"));
        }
        if (self.virtual_key == 0x43 || self.virtual_key == 0x56) && self.modifiers == MOD_CONTROL {
            return Some(tr(lang, "err.shortcut_reserved_native"));
        }
        None
    }
}

fn key_name(vk: u32, lang: Language) -> String {
    match vk {
        0x30..=0x39 | 0x41..=0x5A => char::from_u32(vk).unwrap_or('?').to_string(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x20 => {
            if lang == Language::ZhHans {
                "空格".to_string()
            } else {
                "Space".to_string()
            }
        }
        0x09 => "Tab".to_string(),
        0x0D => "Enter".to_string(),
        0x1B => "Esc".to_string(),
        0x08 => "Backspace".to_string(),
        0x2E => "Delete".to_string(),
        0x25 => "←".to_string(),
        0x26 => "↑".to_string(),
        0x27 => "→".to_string(),
        0x28 => "↓".to_string(),
        _ => format!("0x{vk:02X}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShortcutOptions {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_copy_binding")]
    pub copy: ShortcutBinding,
    #[serde(default = "default_paste_binding")]
    pub paste: ShortcutBinding,
}

fn default_true() -> bool {
    true
}

fn default_copy_binding() -> ShortcutBinding {
    ShortcutBinding::new(0x43, MOD_CONTROL | MOD_ALT)
}

fn default_paste_binding() -> ShortcutBinding {
    ShortcutBinding::new(0x56, MOD_CONTROL | MOD_ALT)
}

impl Default for ShortcutOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            copy: default_copy_binding(),
            paste: default_paste_binding(),
        }
    }
}

impl ShortcutOptions {
    pub fn validate(&self, lang: Language) -> Option<String> {
        if !self.enabled {
            return None;
        }
        if let Some(err) = self.copy.validate(lang) {
            return Some(tr_fmt(lang, "err.shortcut_copy_prefix", &[&err]));
        }
        if let Some(err) = self.paste.validate(lang) {
            return Some(tr_fmt(lang, "err.shortcut_paste_prefix", &[&err]));
        }
        if self.copy == self.paste {
            return Some(tr(lang, "err.shortcut_duplicate"));
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    #[serde(default)]
    pub language: Language,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default = "default_directory")]
    pub directory: String,
    #[serde(default)]
    pub network_mode: NetworkMode,
    #[serde(default)]
    pub transport_mode: TransportMode,
    #[serde(default)]
    pub relay_endpoint: String,
    #[serde(default)]
    pub receive_directory: String,
    #[serde(default = "default_receive_interval")]
    pub receive_interval_seconds: u32,
    #[serde(default)]
    pub receive_conflict_policy: ReceiveConflictPolicy,
    #[serde(default = "default_ttl_days")]
    pub ttl_days: u32,
    #[serde(default = "default_true")]
    pub show_transfer_progress: bool,
    #[serde(default)]
    pub restore_on_resend: bool,
    #[serde(default)]
    pub start_with_windows: bool,
    #[serde(default = "default_text_remote_name")]
    pub text_remote_name: String,
    #[serde(default = "default_true")]
    pub auto_decrypt: bool,
    #[serde(default = "default_decrypt_prefix")]
    pub decrypt_prefix: String,
    #[serde(default)]
    pub directory_exclusion_rules: String,
    #[serde(default = "default_true")]
    pub fast_compression: bool,
    #[serde(default)]
    pub shortcuts: ShortcutOptions,
}

fn default_port() -> u16 {
    21
}

fn default_directory() -> String {
    "/".to_string()
}

fn default_receive_interval() -> u32 {
    5
}

fn default_ttl_days() -> u32 {
    90
}

fn default_text_remote_name() -> String {
    "copy.temp".to_string()
}

fn default_decrypt_prefix() -> String {
    "/jiemi/".to_string()
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            language: Language::ZhHans,
            host: String::new(),
            port: default_port(),
            username: String::new(),
            directory: default_directory(),
            network_mode: NetworkMode::Unconfigured,
            transport_mode: TransportMode::Direct,
            relay_endpoint: String::new(),
            receive_directory: String::new(),
            receive_interval_seconds: default_receive_interval(),
            receive_conflict_policy: ReceiveConflictPolicy::BatchSubdir,
            ttl_days: default_ttl_days(),
            show_transfer_progress: true,
            restore_on_resend: false,
            start_with_windows: false,
            text_remote_name: default_text_remote_name(),
            auto_decrypt: true,
            decrypt_prefix: default_decrypt_prefix(),
            directory_exclusion_rules: String::new(),
            fast_compression: true,
            shortcuts: ShortcutOptions::default(),
        }
    }
}

impl AppSettings {
    pub fn validate_for_storage(&self, lang: Language) -> Option<String> {
        if self.port == 0 {
            return Some(tr(lang, "err.invalid_port"));
        }
        if !(1..=3650).contains(&self.ttl_days) {
            return Some(tr(lang, "err.invalid_ttl"));
        }
        if !(2..=3600).contains(&self.receive_interval_seconds) {
            return Some(tr(lang, "err.invalid_interval"));
        }
        if let Some(err) = validate_receive_directory(&self.receive_directory, lang) {
            return Some(err);
        }
        if !self.directory.trim().is_empty() {
            if let Some(err) = validate_remote_directory(&self.directory, lang) {
                return Some(err);
            }
        }
        if !self.relay_endpoint.trim().is_empty() {
            if let Some(err) = validate_relay_endpoint(&self.relay_endpoint, lang) {
                return Some(err);
            }
        }
        if let Err(err) = DirectoryExclusions::parse(&self.directory_exclusion_rules, lang) {
            return Some(err);
        }
        self.shortcuts.validate(lang)
    }

    pub fn validate_for_direct_ftp(&self, lang: Language) -> Option<String> {
        let host = self.host.trim();
        if host.is_empty() {
            return Some(tr(lang, "err.empty_host"));
        }
        if host.len() > 253
            || host.contains("://")
            || host.chars().any(|c| {
                c.is_whitespace() || matches!(c, '/' | '\\' | '@' | '?' | '#' | '\r' | '\n' | '\t')
            })
        {
            return Some(tr(lang, "err.invalid_host"));
        }
        if self.port == 0 {
            return Some(tr(lang, "err.invalid_port"));
        }
        if self.username.is_empty() {
            return Some(tr(lang, "err.empty_username"));
        }
        if self.username.contains(':') || self.username.chars().any(char::is_control) {
            return Some(tr(lang, "err.invalid_username"));
        }
        if let Some(err) = validate_remote_directory(&self.directory, lang) {
            return Some(err);
        }
        if let Some(err) = validate_protocol_name(&self.text_remote_name, lang) {
            return Some(err);
        }
        self.validate_for_storage(lang)
    }

    pub fn validate_for_transfer(&self, lang: Language) -> Option<String> {
        if let Some(err) = validate_remote_directory(&self.directory, lang) {
            return Some(err);
        }
        if let Some(err) = validate_protocol_name(&self.text_remote_name, lang) {
            return Some(err);
        }
        match self.transport_mode {
            TransportMode::Direct => self.validate_for_direct_ftp(lang),
            TransportMode::Relay => {
                if self.relay_endpoint.trim().is_empty() {
                    return Some(tr(lang, "err.empty_relay_endpoint"));
                }
                if let Some(err) = validate_relay_endpoint(&self.relay_endpoint, lang) {
                    return Some(err);
                }
                self.validate_for_storage(lang)
            }
            TransportMode::Auto => {
                if let Some(err) = self.validate_for_direct_ftp(lang) {
                    return Some(err);
                }
                if self.relay_endpoint.trim().is_empty() {
                    return Some(tr(lang, "err.empty_relay_endpoint"));
                }
                validate_relay_endpoint(&self.relay_endpoint, lang)
            }
        }
    }
}

pub fn normalize_relay_endpoint(endpoint: &str) -> String {
    endpoint.trim().trim_end_matches('/').to_string()
}

pub fn validate_relay_endpoint(endpoint: &str, lang: Language) -> Option<String> {
    let trimmed = normalize_relay_endpoint(endpoint);
    if trimmed.is_empty() {
        return Some(tr(lang, "err.empty_relay_endpoint"));
    }
    if trimmed.len() > 512
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '@' | '\\'))
    {
        return Some(tr(lang, "err.invalid_relay_endpoint"));
    }

    let (is_http, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (false, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (true, r)
    } else {
        return Some(tr(lang, "err.relay_https_required"));
    };

    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Some(tr(lang, "err.invalid_relay_endpoint"));
    }
    let host_part = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((v6, after_close)) = after_open.split_once(']') else {
            return Some(tr(lang, "err.invalid_relay_endpoint"));
        };
        if v6.is_empty() {
            return Some(tr(lang, "err.invalid_relay_endpoint"));
        }
        if let Some(port_str) = after_close.strip_prefix(':') {
            if port_str.parse::<u16>().ok().filter(|p| *p >= 1).is_none() {
                return Some(tr(lang, "err.invalid_relay_endpoint"));
            }
        } else if !after_close.is_empty() {
            return Some(tr(lang, "err.invalid_relay_endpoint"));
        }
        v6
    } else {
        let (host, port_opt) = match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        if host.is_empty() || host.contains(':') {
            return Some(tr(lang, "err.invalid_relay_endpoint"));
        }
        if let Some(port_str) = port_opt {
            if port_str.parse::<u16>().ok().filter(|p| *p >= 1).is_none() {
                return Some(tr(lang, "err.invalid_relay_endpoint"));
            }
        }
        host
    };

    if is_http {
        let lower = host_part.to_ascii_lowercase();
        if !matches!(lower.as_str(), "127.0.0.1" | "::1" | "localhost") {
            return Some(tr(lang, "err.relay_https_required"));
        }
    }
    None
}

pub fn validate_protocol_name(value: &str, lang: Language) -> Option<String> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.starts_with("folder:")
        || value.starts_with("877D1C:")
        || value
            .chars()
            .any(|c| matches!(c, ',' | '|' | '/' | '\\' | '\r' | '\n' | '\0'))
    {
        return Some(tr_fmt(lang, "err.invalid_name", &[value]));
    }
    None
}

pub fn validate_remote_directory(value: &str, lang: Language) -> Option<String> {
    if !value.starts_with('/')
        || value.split('/').any(|seg| seg == "..")
        || value
            .chars()
            .any(|c| matches!(c, '\r' | '\n' | '\0' | '\\'))
    {
        return Some(tr(lang, "err.invalid_directory"));
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HistoryKind {
    Text,
    File,
    Image,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub id: Uuid,
    pub date: DateTime<Local>,
    pub kind: HistoryKind,
    pub content: String,
    pub paths: Vec<String>,
    /// Internal stable status token ("local_only", "queued", "sending", "sent", "failed", "cancelled", "received")
    pub status: String,
}

impl HistoryEntry {
    pub fn new_text(content: String) -> Self {
        Self {
            id: Uuid::new_v4(),
            date: Local::now(),
            kind: HistoryKind::Text,
            content,
            paths: Vec::new(),
            status: "local_only".to_string(),
        }
    }

    pub fn new_files(paths: Vec<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            date: Local::now(),
            kind: HistoryKind::File,
            content: String::new(),
            paths,
            status: "local_only".to_string(),
        }
    }

    pub fn new_image(path: String) -> Self {
        Self {
            id: Uuid::new_v4(),
            date: Local::now(),
            kind: HistoryKind::Image,
            content: String::new(),
            paths: vec![path],
            status: "local_only".to_string(),
        }
    }

    pub fn title(&self) -> String {
        if self.kind == HistoryKind::Text {
            self.content.clone()
        } else {
            self.paths
                .iter()
                .map(|p| {
                    Path::new(p)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(p.as_str())
                        .to_string()
                })
                .collect::<Vec<_>>()
                .join("、")
        }
    }

    pub fn localized_status(&self, lang: Language) -> String {
        let key = match self.status.as_str() {
            "local_only" | "仅本地" => "status.local_only",
            "queued" | "等待发送" => "status.queued",
            "sending" | "发送中" => "status.sending",
            "sent" | "已发送" => "status.sent",
            "failed" | "发送失败" => "status.failed",
            "cancelled" | "已取消" => "status.cancelled",
            "received" | "已接收" => "status.received",
            other => return other.to_string(),
        };
        tr(lang, key)
    }

    pub fn clone_for_resend(&self) -> Self {
        Self {
            id: Uuid::new_v4(),
            date: Local::now(),
            kind: self.kind,
            content: self.content.clone(),
            paths: self.paths.clone(),
            status: "queued".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TransferLogLevel {
    Info,
    Success,
    Warning,
    Error,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferLogEntry {
    pub id: Uuid,
    pub date: DateTime<Local>,
    pub level: TransferLogLevel,
    pub message: String,
}

impl TransferLogEntry {
    pub fn new(level: TransferLogLevel, message: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            date: Local::now(),
            level,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransferDirection {
    #[default]
    Upload,
    Download,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransferPhase {
    #[default]
    Idle,
    Preparing,
    Uploading,
    Publishing,
    Downloading,
    Verifying,
    Extracting,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
}

impl TransferPhase {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            TransferPhase::Preparing
                | TransferPhase::Uploading
                | TransferPhase::Publishing
                | TransferPhase::Downloading
                | TransferPhase::Verifying
                | TransferPhase::Extracting
                | TransferPhase::Cancelling
        )
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TransferPhase::Completed | TransferPhase::Failed | TransferPhase::Cancelled
        )
    }

    pub fn label(self, lang: Language) -> String {
        let key = match self {
            TransferPhase::Idle => "phase.idle",
            TransferPhase::Preparing => "phase.preparing",
            TransferPhase::Uploading => "phase.uploading",
            TransferPhase::Publishing => "phase.publishing",
            TransferPhase::Downloading => "phase.downloading",
            TransferPhase::Verifying => "phase.verifying",
            TransferPhase::Extracting => "phase.extracting",
            TransferPhase::Cancelling => "phase.cancelling",
            TransferPhase::Completed => "phase.completed",
            TransferPhase::Failed => "phase.failed",
            TransferPhase::Cancelled => "phase.cancelled",
        };
        tr(lang, key)
    }
}

#[derive(Debug, Clone, Default)]
pub struct TransferProgressSnapshot {
    pub id: Option<Uuid>,
    pub direction: TransferDirection,
    pub phase: TransferPhase,
    pub title: String,
    pub current_item: String,
    pub fraction: Option<f64>,
    pub uploaded_bytes: u64,
    pub total_bytes: u64,
    pub queued_count: usize,
    pub detail: String,
}
