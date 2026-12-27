use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::ftp_client::{FtpClient, FtpConfig};
use crate::i18n::{tr, Language};
use crate::models::{AppSettings, TransportMode};
use crate::network_policy::require_upload;
use crate::preparation::PreparedTransfer;
use crate::progress::{TransferByteProgress, TransferProgressValues};
#[cfg(feature = "relay-client")]
use crate::relay_client::{validate_relay_inputs, RelayUploadClient};

const AUTO_DIRECT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferRoute {
    Direct,
    Relay,
}

pub struct FtpTransferService;

impl FtpTransferService {
    /// Read-only connection test for direct FTP mode (kept for backward compatibility).
    pub fn test_connection(
        settings: &AppSettings,
        password: &str,
        lang: Language,
    ) -> Result<(), String> {
        Self::test_connection_with_relay(settings, password, "", lang).map(|_| ())
    }

    /// Read-only connection test supporting Direct, Auto (fast TCP probe + relay fallback), and Relay modes.
    pub fn test_connection_with_relay(
        settings: &AppSettings,
        ftp_password: &str,
        relay_token: &str,
        lang: Language,
    ) -> Result<TransferRoute, String> {
        validate_transfer_credentials(settings, ftp_password, relay_token, lang)?;

        match settings.transport_mode {
            TransportMode::Direct => {
                Self::test_direct_ftp(settings, ftp_password, lang)?;
                Ok(TransferRoute::Direct)
            }
            TransportMode::Relay => {
                Self::test_relay(settings, relay_token, lang)?;
                Ok(TransferRoute::Relay)
            }
            TransportMode::Auto => {
                if FtpClient::probe_tcp(&settings.host, settings.port, AUTO_DIRECT_PROBE_TIMEOUT) {
                    Self::test_direct_ftp(settings, ftp_password, lang)?;
                    Ok(TransferRoute::Direct)
                } else {
                    Self::test_relay(settings, relay_token, lang)?;
                    Ok(TransferRoute::Relay)
                }
            }
        }
    }

    fn test_direct_ftp(
        settings: &AppSettings,
        password: &str,
        lang: Language,
    ) -> Result<(), String> {
        let config = FtpConfig {
            host: settings.host.trim().to_string(),
            port: settings.port,
            username: settings.username.clone(),
            password: password.to_string(),
            connect_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(5),
            deadline: Some(Instant::now() + Duration::from_secs(10)),
        };
        let mut client = FtpClient::connect(&config, lang)?;
        client.cwd(&settings.directory, lang)?;
        client.quit();
        Ok(())
    }

    fn test_relay(
        settings: &AppSettings,
        relay_token: &str,
        lang: Language,
    ) -> Result<(), String> {
        #[cfg(feature = "relay-client")]
        {
            RelayUploadClient::test_connection(
                &settings.relay_endpoint,
                relay_token,
                &settings.directory,
                lang,
            )
        }
        #[cfg(not(feature = "relay-client"))]
        {
            let _ = (settings, relay_token);
            Err(tr(lang, "err.relay_unsupported"))
        }
    }

    pub fn upload_prepared<F>(
        prepared: &PreparedTransfer,
        settings: &AppSettings,
        password: &str,
        cancel: &AtomicBool,
        lang: Language,
        on_progress: F,
    ) -> Result<(), String>
    where
        F: FnMut(usize, TransferProgressValues),
    {
        Self::upload_prepared_with_relay(
            prepared,
            settings,
            password,
            "",
            cancel,
            lang,
            |_| {},
            on_progress,
        )
        .map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upload_prepared_with_relay<R, F>(
        prepared: &PreparedTransfer,
        settings: &AppSettings,
        ftp_password: &str,
        relay_token: &str,
        cancel: &AtomicBool,
        lang: Language,
        mut on_route: R,
        mut on_progress: F,
    ) -> Result<TransferRoute, String>
    where
        R: FnMut(TransferRoute),
        F: FnMut(usize, TransferProgressValues),
    {
        require_upload(settings, lang)?;
        validate_transfer_credentials(settings, ftp_password, relay_token, lang)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(tr(lang, "err.cancelled"));
        }

        let route = match settings.transport_mode {
            TransportMode::Direct => TransferRoute::Direct,
            TransportMode::Relay => TransferRoute::Relay,
            TransportMode::Auto => {
                if FtpClient::probe_tcp(&settings.host, settings.port, AUTO_DIRECT_PROBE_TIMEOUT) {
                    TransferRoute::Direct
                } else {
                    TransferRoute::Relay
                }
            }
        };
        on_route(route);

        let sizes: Vec<u64> = prepared.files.iter().map(|f| f.size).collect();
        let tracker = TransferByteProgress::new(sizes);
        on_progress(0, tracker.update(None, 0.0));

        match route {
            TransferRoute::Direct => {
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

                for (index, upload) in prepared.files.iter().enumerate() {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(tr(lang, "err.cancelled"));
                    }
                    client.upload_file(
                        &upload.local_path,
                        &upload.directory,
                        &upload.remote_name,
                        cancel,
                        lang,
                        |sent, total| {
                            let frac = if total == 0 {
                                1.0
                            } else {
                                (sent as f64 / total as f64).clamp(0.0, 0.99)
                            };
                            on_progress(index, tracker.update(Some(index), frac));
                        },
                    )?;
                    on_progress(index, tracker.update(Some(index), 1.0));
                }

                client.quit();
                Ok(TransferRoute::Direct)
            }
            TransferRoute::Relay => {
                #[cfg(feature = "relay-client")]
                {
                    for (index, upload) in prepared.files.iter().enumerate() {
                        if cancel.load(Ordering::Relaxed) {
                            return Err(tr(lang, "err.cancelled"));
                        }
                        RelayUploadClient::upload_file(
                            &settings.relay_endpoint,
                            relay_token,
                            &upload.local_path,
                            &upload.directory,
                            &upload.remote_name,
                            cancel,
                            lang,
                            |sent, total| {
                                let frac = if total == 0 {
                                    1.0
                                } else {
                                    (sent as f64 / total as f64).clamp(0.0, 0.99)
                                };
                                on_progress(index, tracker.update(Some(index), frac));
                            },
                        )?;
                        on_progress(index, tracker.update(Some(index), 1.0));
                    }
                    Ok(TransferRoute::Relay)
                }
                #[cfg(not(feature = "relay-client"))]
                {
                    Err(tr(lang, "err.relay_unsupported"))
                }
            }
        }
    }
}

/// Direct FTP credential validation (used by Internal receive mode and legacy callers).
pub fn validate_credentials(
    settings: &AppSettings,
    password: &str,
    lang: Language,
) -> Result<(), String> {
    if let Some(err) = settings.validate_for_direct_ftp(lang) {
        return Err(err);
    }
    if password.is_empty() {
        return Err(tr(lang, "err.empty_password"));
    }
    if password.chars().any(char::is_control) {
        return Err(tr(lang, "err.invalid_password"));
    }
    Ok(())
}

/// Validates FTP and/or relay credentials according to `settings.transport_mode`.
pub fn validate_transfer_credentials(
    settings: &AppSettings,
    ftp_password: &str,
    relay_token: &str,
    lang: Language,
) -> Result<(), String> {
    if let Some(err) = settings.validate_for_transfer(lang) {
        return Err(err);
    }
    let needs_ftp = matches!(
        settings.transport_mode,
        TransportMode::Direct | TransportMode::Auto
    );
    let needs_relay = matches!(
        settings.transport_mode,
        TransportMode::Relay | TransportMode::Auto
    );
    if needs_ftp {
        if ftp_password.is_empty() {
            return Err(tr(lang, "err.empty_password"));
        }
        if ftp_password.chars().any(char::is_control) {
            return Err(tr(lang, "err.invalid_password"));
        }
    }
    if needs_relay {
        #[cfg(feature = "relay-client")]
        {
            validate_relay_inputs(&settings.relay_endpoint, relay_token, lang)?;
        }
        #[cfg(not(feature = "relay-client"))]
        {
            let _ = relay_token;
            return Err(tr(lang, "err.relay_unsupported"));
        }
    }
    Ok(())
}
