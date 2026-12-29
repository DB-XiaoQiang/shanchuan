use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{Local, Utc};
use eframe::egui;
use shanchuan_core::ftp_client::FtpSessionPool;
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
use shanchuan_core::updater::{
    apply_verified_update_to_exe, discover_external_github_update, discover_internal_update,
    download_discovered_update, relay_update_to_ftp, DiscoveredRustUpdate, UpdateDownloadProgress,
    UpdateManifestVerifier, UpdateStore, VerifiedRustUpdate,
};
use uuid::Uuid;

use crate::overlay::{OverlayAction, OverlayCardModel, ProgressOverlayController};
use crate::platform::{
    apply_shortcuts, clipboard_sequence_number, new_main_window_waker, read_clipboard,
    send_native_copy, send_native_paste, set_start_with_windows, write_clipboard_files,
    write_clipboard_text, ClipboardContent, CredentialStoreBackend, HiddenWindowHeartbeat,
    HotkeyEvent, HotkeyHandle, MainWindowWaker, NativeProgressOverlay, SingleInstanceGuard,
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
        manual: bool,
        result: Result<ReceiveBatchResult, String>,
        cancelled: bool,
    },
    UpdateProgress(UpdateDownloadProgress),
    UpdateCheckDone {
        manual: bool,
        mode: NetworkMode,
        discovered: Option<Box<DiscoveredRustUpdate>>,
        candidate: Option<Box<VerifiedRustUpdate>>,
        relayed_version: Option<String>,
        relay_error: Option<String>,
        check_error: Option<String>,
    },
    UpdateDownloadDone {
        result: Result<Box<VerifiedRustUpdate>, String>,
        relayed_version: Option<String>,
        relay_error: Option<String>,
    },
    ClipboardCaptured(Option<ClipboardContent>),
}

#[derive(Clone)]
struct EventSender {
    tx: mpsc::Sender<WorkerEvent>,
    waker: MainWindowWaker,
}

impl EventSender {
    fn send(&self, event: WorkerEvent) -> bool {
        let ok = self.tx.send(event).is_ok();
        self.waker.wake();
        ok
    }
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
    instance_guard: Option<SingleInstanceGuard>,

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
    pub overlay_controller: ProgressOverlayController,
    pub overlay_model: OverlayCardModel,

    // Connection test state
    pub testing_connection: bool,
    pub connection_test_result: Option<(bool, String)>,

    // Receive polling state
    receive_pool: Arc<FtpSessionPool>,
    pub receive_checking: bool,
    pub active_receive_token: Option<Uuid>,
    receive_cancel: Arc<AtomicBool>,
    pub last_receive_time: Option<String>,
    pub last_receive_summary: Option<String>,
    last_poll_instant: Instant,
    receive_consecutive_failures: u32,
    last_receive_error_logged: Option<(String, Instant)>,

    // Signed auto-update state (two-stage discovery -> user-triggered download -> install & restart)
    update_store: UpdateStore,
    pub update_checking: bool,
    pub update_downloading: bool,
    pub update_background_download: bool,
    pub show_update_dialog: bool,
    pub update_discovered: Option<DiscoveredRustUpdate>,
    pub update_candidate: Option<VerifiedRustUpdate>,
    pub update_skipped_version: Option<String>,
    pub update_download: Option<UpdateDownloadProgress>,
    pub update_download_error: Option<String>,
    pub update_status: String,
    pub update_relay_status: Option<String>,
    pub update_last_check: Option<String>,
    pub update_install_pending: bool,
    last_update_poll_instant: Instant,
    update_cancel: Arc<AtomicBool>,

    // Modal state
    pub show_rules_modal: bool,
    pub should_quit: bool,

    // Platform integrations
    waker: MainWindowWaker,
    _heartbeat: HiddenWindowHeartbeat,
    hotkey_handle: HotkeyHandle,
    hotkey_capturing: Arc<AtomicBool>,
    tray: Option<TrayController>,
    native_overlay: Option<NativeProgressOverlay>,
    pub logo_texture: Option<egui::TextureHandle>,

    // Async events back to UI
    event_tx: EventSender,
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

        let waker = new_main_window_waker(cc.egui_ctx.clone());
        waker.bind_current_thread_window();
        let heartbeat = HiddenWindowHeartbeat::start(waker.clone());
        let hotkey_handle = apply_shortcuts(&settings.shortcuts, lang, waker.clone());
        let tray = TrayController::new(lang, waker.clone());
        let native_overlay = NativeProgressOverlay::new(waker.clone());
        let (raw_tx, event_rx) = mpsc::channel();
        let event_tx = EventSender {
            tx: raw_tx,
            waker: waker.clone(),
        };

        let draft = settings.clone();
        let port_input = draft.port.to_string();
        let interval_input = draft.receive_interval_seconds.to_string();
        let ttl_input = draft.ttl_days.to_string();

        let update_store = UpdateStore::new(&data_root);
        let update_cancel = Arc::new(AtomicBool::new(false));
        let update_state = update_store.load_state();
        let update_skipped_version = update_state.skipped_version.clone();
        let update_last_check = update_state
            .last_checked_at
            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string());
        let update_candidate = UpdateManifestVerifier::default_embedded(lang)
            .ok()
            .and_then(|v| {
                update_store
                    .load_verified_candidate(env!("CARGO_PKG_VERSION"), &v, &update_cancel, lang)
                    .ok()
                    .flatten()
            });
        let update_status = if let Some(cand) = &update_candidate {
            tr_fmt(lang, "update.status_ready", &[&cand.manifest.version])
        } else if settings.network_mode == NetworkMode::Unconfigured {
            tr(lang, "update.status_unconfigured")
        } else {
            tr(lang, "update.status_idle")
        };
        let update_relay_status = if settings.network_mode == NetworkMode::Internal {
            Some(tr(lang, "update.relay_readonly"))
        } else {
            None
        };

        Self {
            data_root,
            settings_store,
            history_store,
            log_store,
            credential_store,
            instance_guard: Some(instance_guard),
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
            overlay_controller: ProgressOverlayController::new(),
            overlay_model: OverlayCardModel::default(),
            testing_connection: false,
            connection_test_result: None,
            receive_pool: Arc::new(FtpSessionPool::new()),
            receive_checking: false,
            active_receive_token: None,
            receive_cancel: Arc::new(AtomicBool::new(false)),
            last_receive_time: None,
            last_receive_summary: None,
            last_poll_instant: Instant::now() - Duration::from_secs(3600),
            receive_consecutive_failures: 0,
            last_receive_error_logged: None,
            update_store,
            update_checking: false,
            update_downloading: false,
            update_background_download: false,
            show_update_dialog: false,
            update_discovered: None,
            update_candidate,
            update_skipped_version,
            update_download: None,
            update_download_error: None,
            update_status,
            update_relay_status,
            update_last_check,
            update_install_pending: false,
            // Trigger first background check 15 seconds after startup (300s interval -> -285s)
            // so it does not contend with the initial receive poll.
            last_update_poll_instant: Instant::now() - Duration::from_secs(285),
            update_cancel,
            show_rules_modal: false,
            should_quit: false,
            waker,
            _heartbeat: heartbeat,
            hotkey_handle,
            hotkey_capturing: Arc::new(AtomicBool::new(false)),
            tray,
            native_overlay,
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

    pub fn has_native_overlay(&self) -> bool {
        self.native_overlay.is_some()
    }

    pub fn preview_progress_card(&mut self) {
        self.overlay_controller.start_preview(
            &self.progress,
            self.settings.network_mode,
            Instant::now(),
        );
        self.waker.wake();
    }

    pub fn show_progress_card(&mut self) {
        self.overlay_controller
            .show_current(&self.progress, Instant::now());
        self.waker.wake();
    }

    pub fn handle_overlay_action(&mut self, action: OverlayAction) {
        let now = Instant::now();
        match action {
            OverlayAction::Dismiss {
                task_id,
                is_preview,
            } => {
                self.overlay_controller
                    .dismiss(task_id, is_preview, &self.progress, now);
            }
            OverlayAction::Cancel {
                task_id,
                is_preview,
            } => {
                if is_preview {
                    self.overlay_controller
                        .dismiss(task_id, true, &self.progress, now);
                } else if self.progress.id == task_id && self.progress.phase.is_active() {
                    if self.progress.direction == TransferDirection::Download {
                        self.cancel_active_receive();
                    } else {
                        self.cancel_all_transfers();
                    }
                }
            }
        }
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
        let ftp_endpoint_changed = self.draft.host != self.settings.host
            || self.draft.port != self.settings.port
            || self.draft.username != self.settings.username
            || self.draft.directory != self.settings.directory;
        self.settings = self.draft.clone();
        if mode_changed || ftp_endpoint_changed {
            self.receive_pool.clear();
            self.receive_consecutive_failures = 0;
            self.last_receive_error_logged = None;
        }
        if mode_changed {
            if self.settings.network_mode != NetworkMode::Internal {
                self.receive_cancel.store(true, Ordering::Relaxed);
            }
            self.update_relay_status = if self.settings.network_mode == NetworkMode::Internal {
                Some(tr(lang, "update.relay_readonly"))
            } else {
                None
            };
            self.last_update_poll_instant = Instant::now() - Duration::from_secs(285);
        }

        if shortcuts_changed {
            self.hotkey_handle = apply_shortcuts(&self.settings.shortcuts, lang, self.waker.clone());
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

    pub fn is_business_busy(&self) -> bool {
        self.active_token.is_some() || !self.queue.is_empty() || self.receive_checking
    }

    pub fn has_new_version(&self) -> bool {
        self.update_discovered.is_some() || self.update_candidate.is_some()
    }

    pub fn active_new_version(&self) -> Option<&str> {
        self.update_discovered
            .as_ref()
            .map(|d| d.manifest.version.as_str())
            .or_else(|| {
                self.update_candidate
                    .as_ref()
                    .map(|c| c.manifest.version.as_str())
            })
    }

    pub fn active_release_notes(&self) -> &str {
        self.update_discovered
            .as_ref()
            .map(|d| d.manifest.release_notes.as_str())
            .or_else(|| {
                self.update_candidate
                    .as_ref()
                    .map(|c| c.manifest.release_notes.as_str())
            })
            .unwrap_or("")
            .trim()
    }

    pub fn is_current_update_ready(&self) -> bool {
        match (self.active_new_version(), self.update_candidate.as_ref()) {
            (Some(ver), Some(cand)) => {
                cand.manifest.version == ver && !self.update_downloading
            }
            _ => false,
        }
    }

    pub fn is_current_update_skipped(&self) -> bool {
        match (self.active_new_version(), self.update_skipped_version.as_deref()) {
            (Some(ver), Some(skipped)) => ver == skipped,
            _ => false,
        }
    }

    pub fn should_show_update_banner(&self) -> bool {
        self.has_new_version() && !self.show_update_dialog && !self.is_current_update_skipped()
    }

    pub fn skip_current_update(&mut self) {
        let Some(ver) = self.active_new_version().map(|s| s.to_string()) else {
            return;
        };
        self.update_skipped_version = Some(ver.clone());
        let _ = self.update_store.set_skipped_version(Some(ver));
        self.show_update_dialog = false;
        self.update_background_download = false;
    }

    pub fn open_update_dialog(&mut self) {
        if !self.has_new_version() {
            return;
        }
        self.update_background_download = false;
        self.show_update_dialog = true;
    }

    pub fn move_update_download_to_background(&mut self) {
        self.show_update_dialog = false;
        if self.update_downloading {
            self.update_background_download = true;
        }
    }

    pub fn start_update_download(&mut self) {
        let Some(ver) = self.active_new_version().map(|s| s.to_string()) else {
            return;
        };
        if self.update_skipped_version.as_deref() == Some(ver.as_str()) {
            self.update_skipped_version = None;
            let _ = self.update_store.set_skipped_version(None);
        }
        self.update_download_error = None;
        self.update_background_download = false;
        self.show_update_dialog = true;

        if self.is_current_update_ready() || self.update_downloading {
            return;
        }
        let Some(discovered) = self.update_discovered.clone() else {
            return;
        };
        let lang = self.lang();
        let Ok(verifier) = UpdateManifestVerifier::default_embedded(lang) else {
            self.update_download_error = Some(tr(lang, "err.update_invalid_public_key"));
            return;
        };

        self.update_downloading = true;
        self.update_download = Some(UpdateDownloadProgress {
            version: discovered.manifest.version.clone(),
            asset_name: discovered.asset.name.clone(),
            downloaded_bytes: 0,
            total_bytes: discovered.asset.size,
            is_verifying: false,
        });
        self.update_status = tr_fmt(
            lang,
            "update.status_downloading",
            &[
                &discovered.manifest.version,
                &format_bytes(0),
                &format_bytes(discovered.asset.size),
            ],
        );

        let store = self.update_store.clone();
        let settings = self.settings.clone();
        let password = self.password.clone();
        let relay_token = self.relay_token.clone();
        let mode = settings.network_mode;
        let cancel = Arc::new(AtomicBool::new(false));
        self.update_cancel = Arc::clone(&cancel);
        let tx = self.event_tx.clone();

        thread::spawn(move || {
            let tx_prog = tx.clone();
            let res = download_discovered_update(
                &store,
                &discovered,
                &verifier,
                &settings,
                &password,
                &cancel,
                lang,
                move |p| {
                    let _ = tx_prog.send(WorkerEvent::UpdateProgress(p));
                },
            );
            match res {
                Ok(verified) => {
                    let mut relayed_version = None;
                    let mut relay_error = None;
                    if mode == NetworkMode::External {
                        match relay_update_to_ftp(
                            &store,
                            &verified,
                            &verifier,
                            &settings,
                            &password,
                            &relay_token,
                            &cancel,
                            lang,
                        ) {
                            Ok(_) => relayed_version = Some(verified.manifest.version.clone()),
                            Err(err) => relay_error = Some(err),
                        }
                    }
                    let _ = tx.send(WorkerEvent::UpdateDownloadDone {
                        result: Ok(Box::new(verified)),
                        relayed_version,
                        relay_error,
                    });
                }
                Err(err) => {
                    let _ = tx.send(WorkerEvent::UpdateDownloadDone {
                        result: Err(err),
                        relayed_version: None,
                        relay_error: None,
                    });
                }
            }
        });
    }

    pub fn trigger_update_check(&mut self, manual: bool) {
        if self.update_checking || self.update_downloading || self.update_install_pending {
            return;
        }
        let lang = self.lang();
        let mode = self.settings.network_mode;
        if mode == NetworkMode::Unconfigured {
            self.update_status = tr(lang, "update.status_unconfigured");
            return;
        }
        if !manual && self.is_business_busy() {
            return;
        }
        let Ok(verifier) = UpdateManifestVerifier::default_embedded(lang) else {
            self.update_status = tr(lang, "err.update_invalid_public_key");
            return;
        };

        self.update_checking = true;
        self.update_status = tr(lang, "update.status_checking");
        self.last_update_poll_instant = Instant::now();

        let store = self.update_store.clone();
        let settings = self.settings.clone();
        let password = self.password.clone();
        let relay_token = self.relay_token.clone();
        let existing_candidate = self.update_candidate.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.update_cancel = Arc::clone(&cancel);
        let tx = self.event_tx.clone();
        let current_version = env!("CARGO_PKG_VERSION").to_string();

        thread::spawn(move || match mode {
            NetworkMode::Internal => {
                let res = discover_internal_update(
                    &store,
                    &verifier,
                    &current_version,
                    &settings,
                    &password,
                    &cancel,
                    lang,
                );
                match res {
                    Ok(found) => {
                        let _ = tx.send(WorkerEvent::UpdateCheckDone {
                            manual,
                            mode,
                            discovered: found.map(Box::new),
                            candidate: existing_candidate.map(Box::new),
                            relayed_version: None,
                            relay_error: None,
                            check_error: None,
                        });
                    }
                    Err(err) => {
                        let _ = tx.send(WorkerEvent::UpdateCheckDone {
                            manual,
                            mode,
                            discovered: None,
                            candidate: existing_candidate.map(Box::new),
                            relayed_version: None,
                            relay_error: None,
                            check_error: Some(err),
                        });
                    }
                }
            }
            NetworkMode::External => {
                let mut discovered = None;
                let mut check_error = None;
                let state = store.load_state();
                if manual || state.is_external_check_due(Local::now(), Utc::now()) {
                    match discover_external_github_update(
                        &store,
                        &verifier,
                        &current_version,
                        &settings,
                        &cancel,
                        lang,
                    ) {
                        Ok(found) => discovered = found,
                        Err(err) => check_error = Some(err),
                    }
                }

                let mut relayed_version = None;
                let mut relay_error = None;
                if let Some(ref verified) = existing_candidate {
                    match relay_update_to_ftp(
                        &store,
                        verified,
                        &verifier,
                        &settings,
                        &password,
                        &relay_token,
                        &cancel,
                        lang,
                    ) {
                        Ok(_) => relayed_version = Some(verified.manifest.version.clone()),
                        Err(err) => relay_error = Some(err),
                    }
                }

                let _ = tx.send(WorkerEvent::UpdateCheckDone {
                    manual,
                    mode,
                    discovered: discovered.map(Box::new),
                    candidate: existing_candidate.map(Box::new),
                    relayed_version,
                    relay_error,
                    check_error,
                });
            }
            NetworkMode::Unconfigured => {}
        });
    }

    pub fn request_install_update(&mut self, ctx: &egui::Context) {
        if self.update_candidate.is_none()
            || self.update_checking
            || self.update_downloading
            || self.update_install_pending
        {
            return;
        }
        let lang = self.lang();
        self.update_install_pending = true;
        if self.is_business_busy() {
            self.update_status = tr(lang, "update.status_waiting_idle");
        } else {
            self.perform_verified_update_and_restart(ctx);
        }
    }

    fn perform_verified_update_and_restart(&mut self, ctx: &egui::Context) {
        let lang = self.lang();
        let Some(candidate) = self.update_candidate.clone() else {
            self.update_install_pending = false;
            return;
        };
        let Ok(verifier) = UpdateManifestVerifier::default_embedded(lang) else {
            self.update_install_pending = false;
            self.update_status = tr(lang, "err.update_invalid_public_key");
            return;
        };
        let current_exe = match std::env::current_exe() {
            Ok(path) => path,
            Err(_) => {
                self.update_install_pending = false;
                self.update_status = tr(lang, "err.update_apply_failed");
                return;
            }
        };

        self.update_status = tr(lang, "update.status_applying");
        self.push_log(
            TransferLogLevel::Info,
            tr_fmt(lang, "log.update_applying", &[&candidate.manifest.version]),
        );

        match apply_verified_update_to_exe(
            &candidate.cache_dir,
            &current_exe,
            env!("CARGO_PKG_VERSION"),
            &verifier,
            lang,
        ) {
            Ok(_old_backup) => {
                // Release single-instance mutex, pooled FTP session, and native overlay before launching updated binary.
                self.receive_pool.clear();
                self.native_overlay = None;
                let _ = self.instance_guard.take();
                match std::process::Command::new(&current_exe).spawn() {
                    Ok(_) => {
                        self.should_quit = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        std::process::exit(0);
                    }
                    Err(err) => {
                        self.update_install_pending = false;
                        let msg = tr_fmt(lang, "err.update_swap_failed", &[&err.to_string()]);
                        self.update_status = tr_fmt(lang, "update.status_failed", &[&msg]);
                        self.push_log(
                            TransferLogLevel::Error,
                            tr_fmt(lang, "log.update_failed", &[&msg]),
                        );
                    }
                }
            }
            Err(err) => {
                self.update_install_pending = false;
                self.update_status = tr_fmt(lang, "update.status_failed", &[&err]);
                self.push_log(
                    TransferLogLevel::Error,
                    tr_fmt(lang, "log.update_failed", &[&err]),
                );
            }
        }
    }

    pub fn trigger_receive_check(&mut self, manual: bool) {
        if self.receive_checking || self.settings.network_mode != NetworkMode::Internal {
            return;
        }
        let lang = self.lang();
        if self.settings.validate_for_direct_ftp(lang).is_some() || self.password.is_empty() {
            return;
        }
        if manual {
            self.receive_consecutive_failures = 0;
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
        let pool = Arc::clone(&self.receive_pool);
        let tx = self.event_tx.clone();

        thread::spawn(move || {
            let service = FtpReceiveService::new(ReceiveStateStore::new(&root));
            let tx_ev = tx.clone();
            let outcome = service.receive_pending_with_pool(
                &settings,
                &password,
                Some(&pool),
                &cancel,
                lang,
                move |event| {
                    let _ = tx_ev.send(WorkerEvent::ReceiveProgress { token, event });
                },
            );
            let cancelled = cancel.load(Ordering::Relaxed);
            let _ = tx.send(WorkerEvent::ReceiveDone {
                token,
                manual,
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
        self.waker.bind_current_thread_window();

        // 1. Drain tray commands
        let mut show_window = false;
        let mut show_progress = false;
        if let Some(tray) = self.tray.as_ref() {
            while let Ok(cmd) = tray.commands.try_recv() {
                match cmd {
                    TrayCommand::ShowWindow => show_window = true,
                    TrayCommand::ShowProgressCard => show_progress = true,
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
        if show_progress {
            self.show_progress_card();
        }

        // 1b. Drain desktop progress notification actions (Close × / Cancel)
        let mut overlay_actions = Vec::new();
        if let Some(overlay) = self.native_overlay.as_ref() {
            while let Ok(action) = overlay.actions.try_recv() {
                overlay_actions.push(action);
            }
        }
        for action in overlay_actions {
            self.handle_overlay_action(action);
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
                            }
                        }
                    }
                }
                WorkerEvent::ReceiveDone {
                    token,
                    manual,
                    result: res,
                    cancelled,
                } => {
                    if self.active_receive_token != Some(token) {
                        continue;
                    }
                    self.receive_checking = false;
                    self.active_receive_token = None;
                    // Measure the next poll interval from completion, not start, so a slow
                    // timeout never triggers an immediate zero-delay retry storm.
                    self.last_poll_instant = Instant::now();
                    self.last_receive_time = Some(Local::now().format("%H:%M:%S").to_string());
                    if cancelled {
                        self.last_receive_summary = Some(tr(lang, "receive.phase_cancelled"));
                        if self.progress.direction == TransferDirection::Download
                            && self.progress.phase.is_active()
                        {
                            self.progress.phase = TransferPhase::Cancelled;
                            self.progress.detail = tr(lang, "receive.cancelled_detail");
                        }
                        self.push_log(
                            TransferLogLevel::Cancelled,
                            tr(lang, "log.receive_cancelled"),
                        );
                    } else {
                        match res {
                            Ok(batch) => {
                                if self.receive_consecutive_failures > 0 {
                                    self.push_log(
                                        TransferLogLevel::Info,
                                        tr(lang, "log.receive_recovered"),
                                    );
                                }
                                self.receive_consecutive_failures = 0;
                                self.last_receive_error_logged = None;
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
                                self.receive_consecutive_failures =
                                    self.receive_consecutive_failures.saturating_add(1);
                                let formatted = tr_fmt(lang, "receive.result_failed", &[&err]);
                                self.last_receive_summary = Some(formatted.clone());
                                let should_log = manual
                                    || match &self.last_receive_error_logged {
                                        None => true,
                                        Some((prev, at)) => {
                                            prev != &err
                                                || at.elapsed() >= Duration::from_secs(300)
                                        }
                                    };
                                if should_log {
                                    self.last_receive_error_logged =
                                        Some((err.clone(), Instant::now()));
                                    self.push_log(TransferLogLevel::Error, formatted);
                                }
                                if self.progress.direction == TransferDirection::Download
                                    && self.progress.phase.is_active()
                                {
                                    self.progress.phase = TransferPhase::Failed;
                                    self.progress.detail = err;
                                }
                            }
                        }
                    }
                }
                WorkerEvent::UpdateProgress(progress) => {
                    self.update_status = if progress.is_verifying {
                        tr(lang, "update.status_verifying")
                    } else {
                        tr_fmt(
                            lang,
                            "update.status_downloading",
                            &[
                                &progress.version,
                                &format_bytes(progress.downloaded_bytes),
                                &format_bytes(progress.total_bytes),
                            ],
                        )
                    };
                    self.update_download = Some(progress);
                }
                WorkerEvent::UpdateCheckDone {
                    manual,
                    mode,
                    discovered,
                    candidate,
                    relayed_version,
                    relay_error,
                    check_error,
                } => {
                    self.update_checking = false;
                    self.update_last_check =
                        Some(Local::now().format("%Y-%m-%d %H:%M:%S").to_string());

                    let prev_ver = self.active_new_version().map(|s| s.to_string());
                    let discovered = discovered.map(|b| *b);
                    let candidate = candidate.map(|b| *b);
                    if discovered.is_some() {
                        self.update_discovered = discovered.clone();
                    }
                    self.update_candidate = candidate.clone();

                    if manual {
                        if let Some(ver) = self.active_new_version().map(|s| s.to_string()) {
                            if self.update_skipped_version.as_deref() == Some(ver.as_str()) {
                                self.update_skipped_version = None;
                                let _ = self.update_store.set_skipped_version(None);
                            }
                        }
                    }

                    if let Some(ver) = self.active_new_version().map(|s| s.to_string()) {
                        if prev_ver.as_deref() != Some(ver.as_str()) {
                            self.push_log(
                                TransferLogLevel::Success,
                                tr_fmt(lang, "log.update_found", &[&ver]),
                            );
                        }
                    }

                    if let Some(err) = check_error {
                        self.update_status = tr_fmt(lang, "update.status_failed", &[&err]);
                        if manual {
                            self.push_log(
                                TransferLogLevel::Warning,
                                tr_fmt(lang, "log.update_failed", &[&err]),
                            );
                        }
                    } else if self.is_current_update_ready() {
                        if let Some(ref cand) = candidate {
                            self.update_status =
                                tr_fmt(lang, "update.status_ready", &[&cand.manifest.version]);
                        }
                    } else if let Some(ref disc) = self.update_discovered {
                        self.update_status =
                            tr_fmt(lang, "update.status_available", &[&disc.manifest.version]);
                    } else if let Some(ref cand) = candidate {
                        self.update_status =
                            tr_fmt(lang, "update.status_ready", &[&cand.manifest.version]);
                    } else if mode == NetworkMode::Internal {
                        self.update_status = tr(lang, "update.status_no_internal");
                    } else {
                        self.update_status = tr(lang, "update.status_up_to_date");
                    }

                    if mode == NetworkMode::Internal {
                        self.update_relay_status = Some(tr(lang, "update.relay_readonly"));
                    } else if let Some(err) = relay_error {
                        let msg = tr_fmt(lang, "update.relay_failed", &[&err]);
                        self.update_relay_status = Some(msg.clone());
                        if manual {
                            self.push_log(TransferLogLevel::Warning, msg);
                        }
                    } else if let Some(ver) = relayed_version {
                        self.update_relay_status =
                            Some(tr_fmt(lang, "update.relay_relayed", &[&ver]));
                        if prev_ver.as_deref() != Some(ver.as_str()) {
                            self.push_log(
                                TransferLogLevel::Info,
                                tr_fmt(lang, "log.update_relayed", &[&ver]),
                            );
                        }
                    }
                }
                WorkerEvent::UpdateDownloadDone {
                    result,
                    relayed_version,
                    relay_error,
                } => {
                    self.update_downloading = false;
                    self.update_download = None;
                    self.update_background_download = false;
                    match result {
                        Ok(verified_box) => {
                            let verified = *verified_box;
                            let ver = verified.manifest.version.clone();
                            self.update_candidate = Some(verified);
                            self.update_download_error = None;
                            self.update_status = tr_fmt(lang, "update.status_ready", &[&ver]);
                            self.push_log(
                                TransferLogLevel::Success,
                                tr_fmt(lang, "log.update_found", &[&ver]),
                            );
                            if let Some(err) = relay_error {
                                let msg = tr_fmt(lang, "update.relay_failed", &[&err]);
                                self.update_relay_status = Some(msg.clone());
                                self.push_log(TransferLogLevel::Warning, msg);
                            } else if let Some(relayed) = relayed_version {
                                self.update_relay_status =
                                    Some(tr_fmt(lang, "update.relay_relayed", &[&relayed]));
                                self.push_log(
                                    TransferLogLevel::Info,
                                    tr_fmt(lang, "log.update_relayed", &[&relayed]),
                                );
                            }
                        }
                        Err(err) => {
                            self.update_download_error = Some(err.clone());
                            self.update_status = tr_fmt(lang, "update.status_failed", &[&err]);
                            self.push_log(
                                TransferLogLevel::Warning,
                                tr_fmt(lang, "log.update_failed", &[&err]),
                            );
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

        // 4. Periodic internal polling (with gentle backoff after consecutive timeouts)
        if self.settings.network_mode == NetworkMode::Internal
            && !self.receive_checking
            && !self.update_install_pending
        {
            let base = u64::from(self.settings.receive_interval_seconds.max(2));
            let effective_secs = match self.receive_consecutive_failures {
                0 => base,
                1 => base.max(10),
                2 => base.max(15),
                _ => base.max(25),
            };
            if self.last_poll_instant.elapsed() >= Duration::from_secs(effective_secs) {
                self.trigger_receive_check(false);
            }
        }

        // 5. Execute user-approved update as soon as active business transfers/receives become idle
        if self.update_install_pending
            && !self.is_business_busy()
            && !self.update_checking
            && !self.update_downloading
        {
            self.perform_verified_update_and_restart(ctx);
        }

        // 6. Periodic background signed update checks (Internal: FTP read-only every 5m; External: daily 01:00 + relay)
        if !self.update_checking
            && !self.update_downloading
            && !self.update_install_pending
            && !self.is_business_busy()
            && self.settings.network_mode != NetworkMode::Unconfigured
            && self.last_update_poll_instant.elapsed() >= Duration::from_secs(300)
        {
            let state = self.update_store.load_state();
            let backoff_ok = state
                .next_check_attempt_utc
                .is_none_or(|next| Utc::now() >= next);
            if backoff_ok {
                let due = match self.settings.network_mode {
                    NetworkMode::Internal => true,
                    NetworkMode::External => {
                        state.is_external_check_due(Local::now(), Utc::now())
                            || self.update_candidate.is_some()
                    }
                    NetworkMode::Unconfigured => false,
                };
                if due {
                    self.trigger_update_check(false);
                } else {
                    self.last_update_poll_instant = Instant::now();
                }
            } else {
                self.last_update_poll_instant = Instant::now();
            }
        }

        // 7. Synchronize desktop-level floating progress notification card (Win32 native or fallback)
        let dark_mode = ctx.style().visuals.dark_mode;
        let model = self.overlay_controller.build_model(
            &self.progress,
            self.settings.show_transfer_progress,
            self.privacy_mode,
            dark_mode,
            self.lang(),
            Instant::now(),
        );
        if let Some(native) = self.native_overlay.as_mut() {
            native.update(&model);
        }
        self.overlay_model = model;
    }
}

fn load_logo_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let bytes = include_bytes!("../assets/app.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    let color = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
    Some(ctx.load_texture("shanchuan_logo", color, egui::TextureOptions::LINEAR))
}
