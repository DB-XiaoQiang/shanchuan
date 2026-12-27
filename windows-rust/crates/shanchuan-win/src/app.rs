use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use eframe::egui;
use shanchuan_core::i18n::{format_bytes, tr, tr_fmt, Language};
use shanchuan_core::models::{
    AppSettings, HistoryEntry, HistoryKind, NetworkMode, TransferDirection, TransferLogEntry,
    TransferLogLevel, TransferPhase, TransferProgressSnapshot, TransportMode,
};
use shanchuan_core::network_policy::require_upload;
use shanchuan_core::preparation::prepare_transfer;
use shanchuan_core::progress::PrepareStage;
use shanchuan_core::receive::{FtpReceiveService, ReceiveBatchResult, ReceiveProgressEvent};
use shanchuan_core::stores::{
    default_data_root, HistoryStore, ReceiveStateStore, SettingsStore, TransferLogStore,
};
use shanchuan_core::transfer::{
    validate_transfer_credentials, FtpTransferService, TransferRoute,
};
use uuid::Uuid;

use crate::platform::{
    apply_shortcuts, clipboard_sequence_number, read_clipboard, send_native_copy,
    send_native_paste, set_start_with_windows, write_clipboard_files, write_clipboard_text,
    ClipboardContent, CredentialStoreBackend, HotkeyEvent, HotkeyHandle, SingleInstanceGuard,
    SystemCredentialStore, TrayCommand, TrayController,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavPage {
    History,
    Logs,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryFilter {
    All,
    Text,
    File,
    Image,
}

pub enum WorkerEvent {
    PrepareUpdate {
        token: Uuid,
        detail: String,
    },
    Prepared {
        token: Uuid,
        title: String,
        total_bytes: u64,
        excluded: usize,
        elapsed_ms: u128,
    },
    RouteSelected {
        token: Uuid,
        mode: TransportMode,
        route: TransferRoute,
        title: String,
    },
    UploadProgress {
        token: Uuid,
        current_item: String,
        publishing: bool,
        uploaded: u64,
        total: u64,
        fraction: f64,
    },
    UploadDone {
        token: Uuid,
        entry_id: Uuid,
        title: String,
        result: Result<TransferRoute, String>,
        cancelled: bool,
    },
    ConnectionTestDone(Result<(TransportMode, TransferRoute), String>),
    ReceiveProgress {
        token: Uuid,
        event: ReceiveProgressEvent,
    },
    ReceiveDone {
        token: Uuid,
        result: Result<ReceiveBatchResult, String>,
        cancelled: bool,
    },
    ClipboardCaptured(Option<ClipboardContent>),
}

struct QueuedTask {
    entry: HistoryEntry,
    settings: AppSettings,
    password: String,
    relay_token: String,
}

pub struct ShanchuanApp {
    pub data_root: PathBuf,
    settings_store: SettingsStore,
    history_store: HistoryStore,
    log_store: TransferLogStore,
    credential_store: Box<dyn CredentialStoreBackend>,
    _instance_guard: SingleInstanceGuard,

    pub page: NavPage,
    pub settings: AppSettings,
    pub draft: AppSettings,
    pub port_input: String,
    pub interval_input: String,
    pub ttl_input: String,
    pub password: String,
    pub password_dirty: bool,
    pub relay_token: String,
    pub relay_token_dirty: bool,
    pub autosave_message: Option<(bool, String)>,

    pub history: Vec<HistoryEntry>,
    pub selected_history_id: Option<Uuid>,
    pub search_query: String,
    pub history_filter: HistoryFilter,
    pub quick_text_input: String,
    pub privacy_mode: bool,

    pub logs: Vec<TransferLogEntry>,

    // Transfer queue & worker state
    queue: VecDeque<QueuedTask>,
    pub active_token: Option<Uuid>,
    active_cancel: Arc<AtomicBool>,
    pub progress: TransferProgressSnapshot,
    progress_terminal_at: Option<Instant>,

    // Connection test state
    pub testing_connection: bool,
    pub connection_test_result: Option<(bool, String)>,

    // Receive polling state
    pub receive_checking: bool,
    pub active_receive_token: Option<Uuid>,
    receive_cancel: Arc<AtomicBool>,
    pub last_receive_time: Option<String>,
    pub last_receive_summary: Option<String>,
    last_poll_instant: Instant,

    // Modal state
    pub show_rules_modal: bool,
    pub should_quit: bool,

    // Platform integrations
    hotkey_handle: HotkeyHandle,
    hotkey_capturing: Arc<AtomicBool>,
    tray: Option<TrayController>,
    pub logo_texture: Option<egui::TextureHandle>,

    // Async events back to UI
    event_tx: mpsc::Sender<WorkerEvent>,
    event_rx: mpsc::Receiver<WorkerEvent>,
}

impl ShanchuanApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        instance_guard: SingleInstanceGuard,
    ) -> Self {
        crate::fonts::configure_fonts(&cc.egui_ctx);
        let logo_texture = load_logo_texture(&cc.egui_ctx);

        let data_root = default_data_root();
        let settings_store = SettingsStore::new(&data_root);
        let history_store = HistoryStore::new(&data_root);
        let log_store = TransferLogStore::new(&data_root, 1000);
        let credential_store: Box<dyn CredentialStoreBackend> =
            Box::new(SystemCredentialStore::new());

        let settings = settings_store.load().unwrap_or_default();
        let lang = settings.language;
        let password = credential_store
            .read(lang)
            .ok()
            .flatten()
            .unwrap_or_default();
        let relay_token = credential_store
            .read_relay_token(lang)
            .ok()
            .flatten()
            .unwrap_or_default();

        let loaded_history = history_store.load().unwrap_or_default();
        let history = HistoryStore::prune(loaded_history, settings.ttl_days, Local::now());
        let _ = history_store.save(&history);
        let logs = log_store.load().unwrap_or_default();

        let hotkey_handle = apply_shortcuts(&settings.shortcuts, lang);
        let tray = TrayController::new(lang);
        let (event_tx, event_rx) = mpsc::channel();

        let draft = settings.clone();
        let port_input = draft.port.to_string();
        let interval_input = draft.receive_interval_seconds.to_string();
        let ttl_input = draft.ttl_days.to_string();

        Self {
            data_root,
            settings_store,
            history_store,
            log_store,
            credential_store,
            _instance_guard: instance_guard,
            page: NavPage::History,
            settings,
            draft,
            port_input,
            interval_input,
            ttl_input,
            password,
            password_dirty: false,
            relay_token,
            relay_token_dirty: false,
            autosave_message: None,
            history,
            selected_history_id: None,
            search_query: String::new(),
            history_filter: HistoryFilter::All,
            quick_text_input: String::new(),
            privacy_mode: false,
            logs,
            queue: VecDeque::new(),
            active_token: None,
            active_cancel: Arc::new(AtomicBool::new(false)),
            progress: TransferProgressSnapshot::default(),
            progress_terminal_at: None,
            testing_connection: false,
            connection_test_result: None,
            receive_checking: false,
            active_receive_token: None,
            receive_cancel: Arc::new(AtomicBool::new(false)),
            last_receive_time: None,
            last_receive_summary: None,
            last_poll_instant: Instant::now() - Duration::from_secs(3600),
            show_rules_modal: false,
            should_quit: false,
            hotkey_handle,
            hotkey_capturing: Arc::new(AtomicBool::new(false)),
            tray,
            logo_texture,
            event_tx,
            event_rx,
        }
    }

    pub fn lang(&self) -> Language {
        self.settings.language
    }

    pub fn shortcut_status(&self) -> &str {
        &self.hotkey_handle.status
    }

    /// Immediately switches interface language and persists only the language preference,
    /// without rebuilding the window, losing unsaved drafts, or interrupting transfers.
    pub fn set_language_immediately(&mut self, language: Language) {
        if self.settings.language == language && self.draft.language == language {
            return;
        }
        self.settings.language = language;
        self.draft.language = language;
        if let Err(err) = self.settings_store.save(&self.settings) {
            self.autosave_message = Some((false, tr_fmt(language, "settings.autosave_error", &[&err])));
        } else {
            self.autosave_message = Some((true, tr(language, "settings.autosave_ok")));
        }
        if let Some(tray) = self.tray.as_mut() {
            tray.update_language(language);
        }
    }

    pub fn commit_settings_draft(&mut self) {
        let lang = self.lang();
        let parsed_port = match self.port_input.trim().parse::<u16>() {
            Ok(p) if p >= 1 => p,
            _ => {
                self.autosave_message = Some((
                    false,
                    tr_fmt(lang, "settings.autosave_error", &[&tr(lang, "err.invalid_port")]),
                ));
                return;
            }
        };
        let parsed_interval = match self.interval_input.trim().parse::<u32>() {
            Ok(v) if (2..=3600).contains(&v) => v,
            _ => {
                self.autosave_message = Some((
                    false,
                    tr_fmt(
                        lang,
                        "settings.autosave_error",
                        &[&tr(lang, "err.invalid_interval")],
                    ),
                ));
                return;
            }
        };
        let parsed_ttl = match self.ttl_input.trim().parse::<u32>() {
            Ok(v) if (1..=3650).contains(&v) => v,
            _ => {
                self.autosave_message = Some((
                    false,
                    tr_fmt(lang, "settings.autosave_error", &[&tr(lang, "err.invalid_ttl")]),
                ));
                return;
            }
        };

        self.draft.port = parsed_port;
        self.draft.receive_interval_seconds = parsed_interval;
        self.draft.ttl_days = parsed_ttl;

        if let Some(err) = self.draft.validate_for_storage(lang) {
            self.autosave_message = Some((false, tr_fmt(lang, "settings.autosave_error", &[&err])));
            return;
        }

        let shortcuts_changed = self.draft.shortcuts != self.settings.shortcuts;
        let startup_changed = self.draft.start_with_windows != self.settings.start_with_windows;

        if let Err(err) = self.settings_store.save(&self.draft) {
            self.autosave_message = Some((false, tr_fmt(lang, "settings.autosave_error", &[&err])));
            return;
        }

        if self.password_dirty {
            let res = if self.password.is_empty() {
                self.credential_store.delete(lang)
            } else {
                self.credential_store.save(&self.password, lang)
            };
            if let Err(err) = res {
                self.autosave_message =
                    Some((false, tr_fmt(lang, "settings.autosave_error", &[&err])));
                return;
            }
            self.password_dirty = false;
        }

        if self.relay_token_dirty {
            let res = if self.relay_token.is_empty() {
                self.credential_store.delete_relay_token(lang)
            } else {
                self.credential_store.save_relay_token(&self.relay_token, lang)
            };
            if let Err(err) = res {
                self.autosave_message =
                    Some((false, tr_fmt(lang, "settings.autosave_error", &[&err])));
                return;
            }
            self.relay_token_dirty = false;
        }

        let mode_changed = self.draft.network_mode != self.settings.network_mode;
        self.settings = self.draft.clone();
        if mode_changed && self.settings.network_mode != NetworkMode::Internal {
            self.receive_cancel.store(true, Ordering::Relaxed);
        }

        if shortcuts_changed {
            self.hotkey_handle = apply_shortcuts(&self.settings.shortcuts, lang);
        }
        if startup_changed {
            let _ = set_start_with_windows(self.settings.start_with_windows);
        }

        self.autosave_message = Some((true, tr(lang, "settings.autosave_ok")));
    }

    pub fn start_connection_test(&mut self) {
        if self.testing_connection {
            return;
        }
        self.commit_settings_draft();
        let settings = self.settings.clone();
        let password = self.password.clone();
        let relay_token = self.relay_token.clone();
        let mode = settings.transport_mode;
        let lang = self.lang();
        let tx = self.event_tx.clone();
        self.testing_connection = true;
        self.connection_test_result = None;

        thread::spawn(move || {
            let res = FtpTransferService::test_connection_with_relay(
                &settings,
                &password,
                &relay_token,
                lang,
            )
            .map(|route| (mode, route));
            let _ = tx.send(WorkerEvent::ConnectionTestDone(res));
        });
    }

    pub fn enqueue_text(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        let mut entry = HistoryEntry::new_text(text);
        entry.status = "queued".to_string();
        self.add_and_enqueue(entry);
    }

    pub fn enqueue_paths(&mut self, paths: Vec<String>) {
        let valid: Vec<String> = paths.into_iter().filter(|p| !p.trim().is_empty()).collect();
        if valid.is_empty() {
            return;
        }
        let mut entry = HistoryEntry::new_files(valid);
        entry.status = "queued".to_string();
        self.add_and_enqueue(entry);
    }

    pub fn resend_entry(&mut self, entry: &HistoryEntry) {
        if self.settings.restore_on_resend {
            self.copy_entry_to_clipboard(entry);
        }
        let cloned = entry.clone_for_resend();
        self.add_and_enqueue(cloned);
    }

    fn add_and_enqueue(&mut self, entry: HistoryEntry) {
        let lang = self.lang();
        if let Err(err) = require_upload(&self.settings, lang) {
            self.push_log(TransferLogLevel::Warning, err);
            return;
        }
        if let Err(err) = validate_transfer_credentials(
            &self.settings,
            &self.password,
            &self.relay_token,
            lang,
        ) {
            self.push_log(TransferLogLevel::Error, err);
            return;
        }

        let title = entry.title();
        self.selected_history_id = Some(entry.id);
        self.history.insert(0, entry.clone());
        let _ = self.history_store.save(&self.history);

        self.queue.push_back(QueuedTask {
            entry,
            settings: self.settings.clone(),
            password: self.password.clone(),
            relay_token: self.relay_token.clone(),
        });
        self.progress.queued_count = self.queue.len();
        self.push_log(
            TransferLogLevel::Info,
            tr_fmt(lang, "log.enqueued", &[&title, &self.queue.len().to_string()]),
        );
        self.begin_next_transfer();
    }

    fn begin_next_transfer(&mut self) {
        if self.active_token.is_some() {
            return;
        }
        let Some(task) = self.queue.pop_front() else {
            return;
        };

        let token = Uuid::new_v4();
        let lang = self.lang();
        let title = task.entry.title();
        self.active_token = Some(token);
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = Arc::clone(&cancel);

        self.update_history_status(task.entry.id, "sending");
        self.progress_terminal_at = None;
        self.progress = TransferProgressSnapshot {
            id: Some(token),
            direction: TransferDirection::Upload,
            phase: TransferPhase::Preparing,
            title: title.clone(),
            current_item: String::new(),
            fraction: None,
            uploaded_bytes: 0,
            total_bytes: 0,
            queued_count: self.queue.len(),
            detail: tr(lang, "prepare.scanning"),
        };
        self.push_log(
            TransferLogLevel::Info,
            tr_fmt(lang, "log.start_send", &[&title]),
        );

        let tx = self.event_tx.clone();
        thread::spawn(move || {
            let start = Instant::now();
            let timestamp = chrono::Utc::now().timestamp_millis();
            let tx_prep = tx.clone();
            let prepared = match prepare_transfer(
                &task.entry,
                &task.settings,
                timestamp,
                &cancel,
                lang,
                move |p| {
                    let detail = match p.stage {
                        PrepareStage::Scanning => tr(lang, "prepare.scanning"),
                        PrepareStage::Archiving => tr_fmt(
                            lang,
                            "prepare.archiving",
                            &[&p.processed_files.to_string(), &format_bytes(p.processed_bytes)],
                        ),
                        PrepareStage::Copying => tr(lang, "prepare.copying"),
                        PrepareStage::Control => tr(lang, "prepare.control"),
                    };
                    let _ = tx_prep.send(WorkerEvent::PrepareUpdate { token, detail });
                },
            ) {
                Ok(p) => p,
                Err(err) => {
                    let cancelled = cancel.load(Ordering::Relaxed);
                    let _ = tx.send(WorkerEvent::UploadDone {
                        token,
                        entry_id: task.entry.id,
                        title,
                        result: Err(err),
                        cancelled,
                    });
                    return;
                }
            };

            let total_bytes: u64 = prepared.files.iter().map(|f| f.size).sum();
            let _ = tx.send(WorkerEvent::Prepared {
                token,
                title: title.clone(),
                total_bytes,
                excluded: prepared.excluded_item_count,
                elapsed_ms: start.elapsed().as_millis(),
            });

            let total_files = prepared.files.len();
            let is_text = task.entry.kind == HistoryKind::Text;
            let remote_names: Vec<String> =
                prepared.files.iter().map(|f| f.remote_name.clone()).collect();
            let tx_route = tx.clone();
            let title_route = title.clone();
            let mode = task.settings.transport_mode;
            let tx_up = tx.clone();

            let res = FtpTransferService::upload_prepared_with_relay(
                &prepared,
                &task.settings,
                &task.password,
                &task.relay_token,
                &cancel,
                lang,
                move |route| {
                    let _ = tx_route.send(WorkerEvent::RouteSelected {
                        token,
                        mode,
                        route,
                        title: title_route.clone(),
                    });
                },
                move |idx, vals| {
                    let publishing = !is_text && idx + 1 == total_files;
                    let item_name = remote_names.get(idx).cloned().unwrap_or_default();
                    let _ = tx_up.send(WorkerEvent::UploadProgress {
                        token,
                        current_item: item_name,
                        publishing,
                        uploaded: vals.uploaded_bytes,
                        total: vals.total_bytes,
                        fraction: vals.fraction,
                    });
                },
            );

            let cancelled = cancel.load(Ordering::Relaxed);
            let _ = tx.send(WorkerEvent::UploadDone {
                token,
                entry_id: task.entry.id,
                title,
                result: res,
                cancelled,
            });
        });
    }

    pub fn cancel_all_transfers(&mut self) {
        let lang = self.lang();
        while let Some(task) = self.queue.pop_front() {
            self.update_history_status(task.entry.id, "cancelled");
        }
        self.progress.queued_count = 0;
        if self.active_token.is_some() {
            self.active_cancel.store(true, Ordering::Relaxed);
            self.progress.phase = TransferPhase::Cancelling;
            self.progress.detail = tr(lang, "phase.cancelling");
        }
        self.push_log(
            TransferLogLevel::Warning,
            tr(lang, "log.cancel_requested"),
        );
    }

    pub fn cancel_active_receive(&mut self) {
        if !self.receive_checking {
            return;
        }
        let lang = self.lang();
        self.receive_cancel.store(true, Ordering::Relaxed);
        if self.progress.direction == TransferDirection::Download && self.progress.phase.is_active()
        {
            self.progress.phase = TransferPhase::Cancelling;
            self.progress.detail = tr(lang, "phase.cancelling");
        }
        self.push_log(
            TransferLogLevel::Warning,
            tr(lang, "log.receive_cancel_requested"),
        );
    }

    pub fn trigger_receive_check(&mut self) {
        if self.receive_checking || self.settings.network_mode != NetworkMode::Internal {
            return;
        }
        let lang = self.lang();
        if self.settings.validate_for_transfer(lang).is_some() || self.password.is_empty() {
            return;
        }
        let token = Uuid::new_v4();
        let cancel = Arc::new(AtomicBool::new(false));
        self.receive_checking = true;
        self.active_receive_token = Some(token);
        self.receive_cancel = Arc::clone(&cancel);
        self.last_poll_instant = Instant::now();

        let settings = self.settings.clone();
        let password = self.password.clone();
        let root = self.data_root.clone();
        let tx = self.event_tx.clone();

        thread::spawn(move || {
            let service = FtpReceiveService::new(ReceiveStateStore::new(&root));
            let tx_ev = tx.clone();
            let outcome =
                service.receive_pending_with_progress(&settings, &password, &cancel, lang, move |event| {
                    let _ = tx_ev.send(WorkerEvent::ReceiveProgress { token, event });
                });
            let cancelled = cancel.load(Ordering::Relaxed);
            let _ = tx.send(WorkerEvent::ReceiveDone {
                token,
                result: outcome,
                cancelled,
            });
        });
    }

    pub fn copy_entry_to_clipboard(&mut self, entry: &HistoryEntry) {
        let lang = self.lang();
        let res = match entry.kind {
            HistoryKind::Text => write_clipboard_text(&entry.content),
            HistoryKind::File | HistoryKind::Image => write_clipboard_files(&entry.paths),
        };
        if let Err(err) = res {
            self.push_log(TransferLogLevel::Warning, err);
        } else {
            self.push_log(TransferLogLevel::Info, tr(lang, "log.clipboard_copied"));
        }
    }

    pub fn delete_entry(&mut self, id: Uuid) {
        self.history.retain(|e| e.id != id);
        if self.selected_history_id == Some(id) {
            self.selected_history_id = self.history.first().map(|e| e.id);
        }
        let _ = self.history_store.save(&self.history);
        let _ = self.history_store.remove_unreferenced_media(&self.history);
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
        self.selected_history_id = None;
        let _ = self.history_store.save(&self.history);
        let _ = self.history_store.remove_unreferenced_media(&self.history);
        self.push_log(TransferLogLevel::Info, tr(self.lang(), "log.history_cleared"));
    }

    pub fn clear_logs(&mut self) {
        self.logs.clear();
        let _ = self.log_store.save(&self.logs);
    }

    fn update_history_status(&mut self, id: Uuid, status: &str) {
        if let Some(item) = self.history.iter_mut().find(|e| e.id == id) {
            item.status = status.to_string();
            let _ = self.history_store.save(&self.history);
        }
    }

    pub fn push_log(&mut self, level: TransferLogLevel, mut message: String) {
        for secret in [&self.password, &self.relay_token] {
            if !secret.is_empty() {
                message = message.replace(secret.as_str(), "[redacted]");
            }
        }
        self.logs.insert(0, TransferLogEntry::new(level, message));
        if self.logs.len() > 1000 {
            self.logs.truncate(1000);
        }
        let _ = self.log_store.save(&self.logs);
    }

    pub fn poll_background_events(&mut self, ctx: &egui::Context) {
        // 1. Drain tray commands
        let mut show_window = false;
        if let Some(tray) = self.tray.as_ref() {
            while let Ok(cmd) = tray.commands.try_recv() {
                match cmd {
                    TrayCommand::ShowWindow => show_window = true,
                    TrayCommand::Quit => {
                        self.should_quit = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        }
        if show_window {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        // 2. Drain global hotkey events
        while let Ok(event) = self.hotkey_handle.events.try_recv() {
            match event {
                HotkeyEvent::PasteTriggered => {
                    thread::spawn(send_native_paste);
                }
                HotkeyEvent::CopyTriggered => {
                    if self.settings.network_mode != NetworkMode::External {
                        continue;
                    }
                    if self
                        .hotkey_capturing
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        continue;
                    }
                    let lang = self.lang();
                    self.push_log(TransferLogLevel::Info, tr(lang, "log.hotkey_triggered"));
                    let tx = self.event_tx.clone();
                    let guard = Arc::clone(&self.hotkey_capturing);
                    thread::spawn(move || {
                        let before = clipboard_sequence_number();
                        send_native_copy();
                        let deadline = Instant::now() + Duration::from_secs(5);
                        let mut captured = None;
                        while Instant::now() < deadline {
                            if clipboard_sequence_number() != before {
                                thread::sleep(Duration::from_millis(40));
                                captured = read_clipboard();
                                break;
                            }
                            thread::sleep(Duration::from_millis(25));
                        }
                        guard.store(false, Ordering::SeqCst);
                        let _ = tx.send(WorkerEvent::ClipboardCaptured(captured));
                    });
                }
            }
        }

        // 3. Drain worker events
        while let Ok(event) = self.event_rx.try_recv() {
            let lang = self.lang();
            match event {
                WorkerEvent::PrepareUpdate { token, detail } => {
                    if self.active_token == Some(token) && self.progress.phase == TransferPhase::Preparing {
                        self.progress.detail = detail;
                    }
                }
                WorkerEvent::Prepared {
                    token,
                    title,
                    total_bytes,
                    excluded,
                    elapsed_ms,
                } => {
                    if self.active_token == Some(token) {
                        self.progress.total_bytes = total_bytes;
                        let size_str = format_bytes(total_bytes);
                        let ms_str = elapsed_ms.to_string();
                        let msg = if excluded > 0 {
                            tr_fmt(
                                lang,
                                "log.prepared_with_exclusions",
                                &[&title, &size_str, &excluded.to_string(), &ms_str],
                            )
                        } else {
                            tr_fmt(lang, "log.prepared", &[&title, &size_str, &ms_str])
                        };
                        self.push_log(TransferLogLevel::Info, msg);
                    }
                }
                WorkerEvent::RouteSelected {
                    token,
                    mode,
                    route,
                    title,
                } => {
                    if self.active_token == Some(token) && route == TransferRoute::Relay {
                        let msg = if mode == TransportMode::Auto {
                            tr(lang, "log.route_relay_auto")
                        } else {
                            tr_fmt(lang, "log.route_relay", &[&title])
                        };
                        self.push_log(TransferLogLevel::Info, msg);
                    }
                }
                WorkerEvent::UploadProgress {
                    token,
                    current_item,
                    publishing,
                    uploaded,
                    total,
                    fraction,
                } => {
                    if self.active_token == Some(token) {
                        self.progress.phase = if publishing {
                            TransferPhase::Publishing
                        } else {
                            TransferPhase::Uploading
                        };
                        self.progress.current_item = current_item;
                        self.progress.uploaded_bytes = uploaded;
                        self.progress.total_bytes = total;
                        self.progress.fraction = Some(fraction.min(0.99));
                        self.progress.detail = self.progress.phase.label(lang);
                    }
                }
                WorkerEvent::UploadDone {
                    token,
                    entry_id,
                    title,
                    result,
                    cancelled,
                } => {
                    if self.active_token == Some(token) {
                        self.active_token = None;
                        self.progress.queued_count = self.queue.len();
                        if cancelled {
                            self.progress.phase = TransferPhase::Cancelled;
                            self.progress.detail = tr(lang, "phase.cancelled");
                            self.progress_terminal_at = Some(Instant::now());
                            self.update_history_status(entry_id, "cancelled");
                            self.push_log(
                                TransferLogLevel::Cancelled,
                                tr_fmt(lang, "log.upload_cancelled", &[&title]),
                            );
                        } else {
                            match result {
                                Ok(route) => {
                                    self.progress.phase = TransferPhase::Completed;
                                    self.progress.fraction = Some(1.0);
                                    self.progress.uploaded_bytes = self.progress.total_bytes;
                                    self.progress.detail = tr(lang, "phase.completed");
                                    self.progress_terminal_at = Some(Instant::now());
                                    self.update_history_status(entry_id, "sent");
                                    let done_key = if route == TransferRoute::Relay {
                                        "log.upload_done_relay"
                                    } else {
                                        "log.upload_done"
                                    };
                                    self.push_log(
                                        TransferLogLevel::Success,
                                        tr_fmt(lang, done_key, &[&title]),
                                    );
                                }
                                Err(err) => {
                                    self.progress.phase = TransferPhase::Failed;
                                    self.progress.detail = err.clone();
                                    self.progress_terminal_at = None;
                                    self.update_history_status(entry_id, "failed");
                                    self.push_log(
                                        TransferLogLevel::Error,
                                        tr_fmt(lang, "log.upload_failed", &[&title, &err]),
                                    );
                                }
                            }
                        }
                        self.begin_next_transfer();
                    }
                }
                WorkerEvent::ConnectionTestDone(res) => {
                    self.testing_connection = false;
                    self.connection_test_result = Some(match res {
                        Ok((mode, TransferRoute::Relay)) => {
                            let key = if mode == TransportMode::Auto {
                                "log.connection_test_ok_auto_relay"
                            } else {
                                "log.connection_test_ok_relay"
                            };
                            (true, tr(lang, key))
                        }
                        Ok((_, TransferRoute::Direct)) => (true, tr(lang, "settings.connection_ok")),
                        Err(err) => (false, tr_fmt(lang, "settings.connection_fail", &[&err])),
                    });
                }
                WorkerEvent::ReceiveProgress { token, event } => {
                    if self.active_receive_token != Some(token) {
                        continue;
                    }
                    match event {
                        ReceiveProgressEvent::Started {
                            title,
                            total_bytes,
                            remaining_controls,
                            ..
                        } => {
                            self.progress_terminal_at = None;
                            self.progress = TransferProgressSnapshot {
                                id: Some(token),
                                direction: TransferDirection::Download,
                                phase: TransferPhase::Downloading,
                                title: title.clone(),
                                current_item: title.clone(),
                                fraction: total_bytes.map(|_| 0.0),
                                uploaded_bytes: 0,
                                total_bytes: total_bytes.unwrap_or(0),
                                queued_count: remaining_controls,
                                detail: tr_fmt(lang, "progress.downloading_item", &[&title]),
                            };
                        }
                        ReceiveProgressEvent::Downloading {
                            title,
                            current_item,
                            downloaded_bytes,
                            total_bytes,
                            fraction,
                            remaining_controls,
                            ..
                        } => {
                            self.progress_terminal_at = None;
                            let detail = if total_bytes.is_some() {
                                tr_fmt(lang, "progress.downloading_item", &[&current_item])
                            } else {
                                tr_fmt(
                                    lang,
                                    "progress.downloading_unknown",
                                    &[&current_item, &format_bytes(downloaded_bytes)],
                                )
                            };
                            self.progress = TransferProgressSnapshot {
                                id: Some(token),
                                direction: TransferDirection::Download,
                                phase: TransferPhase::Downloading,
                                title,
                                current_item,
                                fraction,
                                uploaded_bytes: downloaded_bytes,
                                total_bytes: total_bytes.unwrap_or(0),
                                queued_count: remaining_controls,
                                detail,
                            };
                        }
                        ReceiveProgressEvent::Verifying {
                            title,
                            current_item,
                            downloaded_bytes,
                            total_bytes,
                            remaining_controls,
                            ..
                        } => {
                            self.progress_terminal_at = None;
                            self.progress = TransferProgressSnapshot {
                                id: Some(token),
                                direction: TransferDirection::Download,
                                phase: TransferPhase::Verifying,
                                title,
                                current_item: current_item.clone(),
                                fraction: None,
                                uploaded_bytes: downloaded_bytes,
                                total_bytes: total_bytes.unwrap_or(downloaded_bytes),
                                queued_count: remaining_controls,
                                detail: tr_fmt(lang, "progress.verifying_item", &[&current_item]),
                            };
                        }
                        ReceiveProgressEvent::Extracting {
                            title,
                            current_item,
                            extracted_files,
                            total_files,
                            extracted_bytes,
                            total_bytes,
                            remaining_controls,
                            ..
                        } => {
                            self.progress_terminal_at = None;
                            let fraction = if total_bytes > 0 {
                                Some((extracted_bytes as f64 / total_bytes as f64).clamp(0.0, 0.999))
                            } else if total_files > 0 {
                                Some((extracted_files as f64 / total_files as f64).clamp(0.0, 0.999))
                            } else {
                                None
                            };
                            self.progress = TransferProgressSnapshot {
                                id: Some(token),
                                direction: TransferDirection::Download,
                                phase: TransferPhase::Extracting,
                                title,
                                current_item: current_item.clone(),
                                fraction,
                                uploaded_bytes: extracted_bytes,
                                total_bytes,
                                queued_count: remaining_controls,
                                detail: tr_fmt(
                                    lang,
                                    "progress.extracting_item",
                                    &[
                                        &current_item,
                                        &extracted_files.to_string(),
                                        &total_files.to_string(),
                                    ],
                                ),
                            };
                        }
                        ReceiveProgressEvent::ItemReceived {
                            entry,
                            is_file_transfer,
                            remaining_controls,
                        } => {
                            let title = entry.title();
                            self.copy_entry_to_clipboard(&entry);
                            self.selected_history_id = Some(entry.id);
                            self.history.insert(0, entry);
                            let _ = self.history_store.save(&self.history);
                            self.push_log(
                                TransferLogLevel::Success,
                                tr_fmt(lang, "log.received_item", &[&title]),
                            );
                            if is_file_transfer && remaining_controls == 0 {
                                self.progress.direction = TransferDirection::Download;
                                self.progress.phase = TransferPhase::Completed;
                                self.progress.fraction = Some(1.0);
                                if self.progress.total_bytes > 0 {
                                    self.progress.uploaded_bytes = self.progress.total_bytes;
                                }
                                self.progress.queued_count = 0;
                                self.progress.detail = tr(lang, "receive.completed_detail");
                                self.progress_terminal_at = Some(Instant::now());
                            }
                        }
                        ReceiveProgressEvent::ItemFailed {
                            failure,
                            is_file_transfer,
                        } => {
                            self.push_log(
                                TransferLogLevel::Error,
                                tr_fmt(
                                    lang,
                                    "log.receive_failed",
                                    &[&failure.control_name, &failure.reason],
                                ),
                            );
                            if is_file_transfer {
                                self.progress.direction = TransferDirection::Download;
                                self.progress.phase = TransferPhase::Failed;
                                self.progress.detail = failure.reason;
                                self.progress_terminal_at = None;
                            }
                        }
                    }
                }
                WorkerEvent::ReceiveDone {
                    token,
                    result: res,
                    cancelled,
                } => {
                    if self.active_receive_token != Some(token) {
                        continue;
                    }
                    self.receive_checking = false;
                    self.active_receive_token = None;
                    self.last_receive_time = Some(Local::now().format("%H:%M:%S").to_string());
                    if cancelled {
                        self.last_receive_summary = Some(tr(lang, "receive.phase_cancelled"));
                        if self.progress.direction == TransferDirection::Download
                            && self.progress.phase.is_active()
                        {
                            self.progress.phase = TransferPhase::Cancelled;
                            self.progress.detail = tr(lang, "receive.cancelled_detail");
                            self.progress_terminal_at = Some(Instant::now());
                        }
                        self.push_log(
                            TransferLogLevel::Cancelled,
                            tr(lang, "log.receive_cancelled"),
                        );
                    } else {
                        match res {
                            Ok(batch) => {
                                let count = batch.received.len();
                                for warn in batch.warnings {
                                    self.push_log(
                                        TransferLogLevel::Warning,
                                        tr_fmt(lang, "log.receive_warning", &[&warn]),
                                    );
                                }
                                if count > 0 {
                                    self.last_receive_summary = Some(tr_fmt(
                                        lang,
                                        "receive.result_received",
                                        &[&count.to_string()],
                                    ));
                                } else {
                                    self.last_receive_summary =
                                        Some(tr(lang, "receive.result_empty"));
                                }
                            }
                            Err(err) => {
                                self.last_receive_summary =
                                    Some(tr_fmt(lang, "receive.result_failed", &[&err]));
                                self.push_log(
                                    TransferLogLevel::Error,
                                    tr_fmt(lang, "receive.result_failed", &[&err]),
                                );
                                if self.progress.direction == TransferDirection::Download
                                    && self.progress.phase.is_active()
                                {
                                    self.progress.phase = TransferPhase::Failed;
                                    self.progress.detail = err;
                                    self.progress_terminal_at = None;
                                }
                            }
                        }
                    }
                }
                WorkerEvent::ClipboardCaptured(content) => match content {
                    Some(ClipboardContent::Text(t)) => self.enqueue_text(t),
                    Some(ClipboardContent::Files(paths)) => self.enqueue_paths(paths),
                    None => self.push_log(
                        TransferLogLevel::Warning,
                        tr(lang, "log.hotkey_no_change"),
                    ),
                },
            }
        }

        // 4. Auto-hide completed/cancelled floating progress card after 3.5 seconds
        if let Some(finished_at) = self.progress_terminal_at {
            if matches!(
                self.progress.phase,
                TransferPhase::Completed | TransferPhase::Cancelled
            ) && finished_at.elapsed() >= Duration::from_millis(3500)
            {
                self.progress.phase = TransferPhase::Idle;
                self.progress_terminal_at = None;
            }
        }

        // 5. Periodic internal polling
        if self.settings.network_mode == NetworkMode::Internal && !self.receive_checking {
            let interval = Duration::from_secs(u64::from(self.settings.receive_interval_seconds.max(2)));
            if self.last_poll_instant.elapsed() >= interval {
                self.trigger_receive_check();
            }
        }
    }
}

fn load_logo_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let bytes = include_bytes!("../assets/app.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    let color = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
    Some(ctx.load_texture("shanchuan_logo", color, egui::TextureOptions::LINEAR))
}
