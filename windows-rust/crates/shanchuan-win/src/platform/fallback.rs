use std::sync::mpsc;

use eframe::egui;
use shanchuan_core::i18n::{tr, Language};
use shanchuan_core::models::ShortcutOptions;

use crate::overlay::{OverlayAction, OverlayCardModel};

use super::{ClipboardContent, CredentialStoreBackend, HotkeyHandle, TrayCommand};

pub struct SingleInstanceGuard;

impl SingleInstanceGuard {
    pub fn acquire() -> Option<Self> {
        Some(Self)
    }
}

#[derive(Clone)]
pub struct MainWindowWaker {
    ctx: egui::Context,
}

impl MainWindowWaker {
    pub fn new(ctx: egui::Context) -> Self {
        Self { ctx }
    }

    pub fn bind_current_thread_window(&self) {}

    pub fn wake(&self) {
        self.ctx.request_repaint();
    }
}

pub struct HiddenWindowHeartbeat;

impl HiddenWindowHeartbeat {
    pub fn start(_waker: MainWindowWaker) -> Self {
        Self
    }
}

pub struct NativeProgressOverlay {
    pub actions: mpsc::Receiver<OverlayAction>,
}

impl NativeProgressOverlay {
    pub fn new(_waker: MainWindowWaker) -> Option<Self> {
        None
    }

    pub fn update(&mut self, _model: &OverlayCardModel) {}
}

pub struct SystemCredentialStore;

impl SystemCredentialStore {
    pub fn new() -> Self {
        Self
    }
}

impl CredentialStoreBackend for SystemCredentialStore {
    fn read(&self, _lang: Language) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn save(&self, _password: &str, _lang: Language) -> Result<(), String> {
        Ok(())
    }

    fn delete(&self, _lang: Language) -> Result<(), String> {
        Ok(())
    }

    fn read_relay_token(&self, _lang: Language) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn save_relay_token(&self, _token: &str, _lang: Language) -> Result<(), String> {
        Ok(())
    }

    fn delete_relay_token(&self, _lang: Language) -> Result<(), String> {
        Ok(())
    }
}

pub fn set_start_with_windows(_enabled: bool) -> Result<(), String> {
    Ok(())
}

pub fn clipboard_sequence_number() -> u32 {
    0
}

pub fn read_clipboard() -> Option<ClipboardContent> {
    None
}

pub fn write_clipboard_text(_text: &str) -> Result<(), String> {
    Ok(())
}

pub fn write_clipboard_files(_paths: &[String]) -> Result<(), String> {
    Ok(())
}

pub fn send_native_copy() {}

pub fn send_native_paste() {}

pub fn register_hotkeys_impl(
    _options: &ShortcutOptions,
    lang: Language,
    _waker: MainWindowWaker,
) -> HotkeyHandle {
    let (_tx, rx) = mpsc::channel();
    HotkeyHandle::new(rx, tr(lang, "log.hotkey_unsupported"), Box::new(()))
}

pub struct TrayController {
    pub commands: mpsc::Receiver<TrayCommand>,
}

impl TrayController {
    pub fn new(_lang: Language, _waker: MainWindowWaker) -> Option<Self> {
        let (_tx, rx) = mpsc::channel();
        Some(Self { commands: rx })
    }

    pub fn update_language(&mut self, _lang: Language) {}
}
