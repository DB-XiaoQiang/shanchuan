use std::sync::mpsc;

use shanchuan_core::i18n::{tr, Language};
use shanchuan_core::models::ShortcutOptions;

use super::{ClipboardContent, CredentialStoreBackend, HotkeyHandle, TrayCommand};

pub struct SingleInstanceGuard;

impl SingleInstanceGuard {
    pub fn acquire() -> Option<Self> {
        Some(Self)
    }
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

pub fn register_hotkeys_impl(_options: &ShortcutOptions, lang: Language) -> HotkeyHandle {
    let (_tx, rx) = mpsc::channel();
    HotkeyHandle::new(rx, tr(lang, "log.hotkey_unsupported"), Box::new(()))
}

pub struct TrayController {
    pub commands: mpsc::Receiver<TrayCommand>,
}

impl TrayController {
    pub fn new(_lang: Language) -> Option<Self> {
        let (_tx, rx) = mpsc::channel();
        Some(Self { commands: rx })
    }

    pub fn update_language(&mut self, _lang: Language) {}
}
