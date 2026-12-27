use std::path::{Path, PathBuf};

use crate::i18n::{tr, Language};
use crate::models::{AppSettings, NetworkMode};

pub fn display_mode(mode: NetworkMode, lang: Language) -> String {
    match mode {
        NetworkMode::Internal => tr(lang, "mode.internal"),
        NetworkMode::External => tr(lang, "mode.external"),
        NetworkMode::Unconfigured => tr(lang, "mode.unconfigured"),
    }
}

pub fn require_upload(settings: &AppSettings, lang: Language) -> Result<(), String> {
    match settings.network_mode {
        NetworkMode::External => Ok(()),
        NetworkMode::Internal => Err(tr(lang, "err.upload_forbidden_internal")),
        NetworkMode::Unconfigured => Err(tr(lang, "err.upload_forbidden_unconfigured")),
    }
}

pub fn require_receive(settings: &AppSettings, lang: Language) -> Result<(), String> {
    match settings.network_mode {
        NetworkMode::Internal => Ok(()),
        NetworkMode::External => Err(tr(lang, "err.receive_forbidden_external")),
        NetworkMode::Unconfigured => Err(tr(lang, "err.receive_forbidden_unconfigured")),
    }
}

pub fn resolve_receive_directory(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        let base = dirs::download_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        return base.join("ShanchuanRust");
    }
    PathBuf::from(expand_env_vars(trimmed))
}

pub fn validate_receive_directory(configured: &str, lang: Language) -> Option<String> {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = expand_env_vars(trimmed);
    let path = Path::new(&expanded);
    if !path.is_absolute() {
        return Some(tr(lang, "err.invalid_receive_dir"));
    }
    None
}

fn expand_env_vars(input: &str) -> String {
    // Support Windows-style %VAR% expansion cleanly on all platforms.
    let mut result = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            let mut var_name = String::new();
            let mut closed = false;
            for next in chars.by_ref() {
                if next == '%' {
                    closed = true;
                    break;
                }
                var_name.push(next);
            }
            if closed && !var_name.is_empty() {
                if let Ok(val) = std::env::var(&var_name) {
                    result.push_str(&val);
                } else {
                    result.push('%');
                    result.push_str(&var_name);
                    result.push('%');
                }
            } else {
                result.push('%');
                result.push_str(&var_name);
            }
        } else {
            result.push(c);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_explicit_network_mode_guards() {
        let mut s = AppSettings::default();
        assert!(require_upload(&s, Language::ZhHans).is_err());
        assert!(require_receive(&s, Language::ZhHans).is_err());

        s.network_mode = NetworkMode::External;
        assert!(require_upload(&s, Language::ZhHans).is_ok());
        assert!(require_receive(&s, Language::ZhHans).is_err());

        s.network_mode = NetworkMode::Internal;
        assert!(require_upload(&s, Language::ZhHans).is_err());
        assert!(require_receive(&s, Language::ZhHans).is_ok());
    }
}
