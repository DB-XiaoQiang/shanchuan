use std::sync::mpsc::Receiver;

use eframe::egui;
use shanchuan_core::i18n::Language;
use shanchuan_core::models::ShortcutOptions;

#[cfg(windows)]
mod overlay_windows;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use overlay_windows::NativeProgressOverlay;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(windows))]
mod fallback;
#[cfg(not(windows))]
pub use fallback::*;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum ClipboardContent {
    Text(String),
    Files(Vec<String>),
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEvent {
    CopyTriggered,
    PasteTriggered,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ShowWindow,
    ShowProgressCard,
    Quit,
}

pub struct HotkeyHandle {
    pub events: Receiver<HotkeyEvent>,
    pub status: String,
    _guard: Box<dyn Send>,
}

impl HotkeyHandle {
    pub fn new(events: Receiver<HotkeyEvent>, status: String, guard: Box<dyn Send>) -> Self {
        Self {
            events,
            status,
            _guard: guard,
        }
    }
}

pub trait CredentialStoreBackend: Send + Sync {
    fn read(&self, lang: Language) -> Result<Option<String>, String>;
    fn save(&self, password: &str, lang: Language) -> Result<(), String>;
    fn delete(&self, lang: Language) -> Result<(), String>;
    fn read_relay_token(&self, lang: Language) -> Result<Option<String>, String>;
    fn save_relay_token(&self, token: &str, lang: Language) -> Result<(), String>;
    fn delete_relay_token(&self, lang: Language) -> Result<(), String>;
}

pub fn apply_shortcuts(
    options: &ShortcutOptions,
    lang: Language,
    waker: MainWindowWaker,
) -> HotkeyHandle {
    register_hotkeys_impl(options, lang, waker)
}

#[allow(dead_code)]
pub fn new_main_window_waker(ctx: egui::Context) -> MainWindowWaker {
    MainWindowWaker::new(ctx)
}
