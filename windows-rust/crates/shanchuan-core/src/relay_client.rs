use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Deserialize;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::Agent;

use crate::i18n::{tr, tr_fmt, Language};
use crate::models::{normalize_relay_endpoint, validate_relay_endpoint};

#[derive(Debug, Deserialize)]
struct RelayErrorBody {
    #[serde(default)]
    error: String,
}

pub struct RelayUploadClient;

impl RelayUploadClient {
    fn build_agent(connect_timeout: Duration, io_timeout: Duration, global_timeout: Option<Duration>) -> Agent {
        let mut builder = Agent::config_builder()
            .tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::NativeTls)
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(connect_timeout))
            .timeout_per_read(Some(io_timeout))
            .timeout_per_write(Some(io_timeout));
        if let Some(global) = global_timeout {
            builder = builder.timeout_global(Some(global));
        }
        builder.build().new_agent()
    }

    /// Read-only end-to-end health check through the HTTPS relay (`109 -> 56 -> LAN FTP`).
    pub fn test_connection(
        endpoint: &str,
        token: &str,
        directory: &str,
        lang: Language,
    ) -> Result<(), String> {
        validate_relay_inputs(endpoint, token, lang)?;
        let base = normalize_relay_endpoint(endpoint);
        let url = format!("{base}/v1/health?dir={}", percent_encode_query(directory));
        let agent = Self::build_agent(
            Duration::from_secs(8),
            Duration::from_secs(10),
            Some(Duration::from_secs(15)),
        );
        let mut response = agent
            .get(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .call()
            .map_err(|e| format_transport_error(e, token, lang))?;

        let status = response.status().as_u16();
        let body_text = response
            .body_mut()
            .read_to_string()
            .unwrap_or_default();
        if status == 200 {
            return Ok(());
        }
        Err(map_http_status_error(status, &body_text, token, lang))
    }

    /// Streams a local file directly over HTTPS PUT to the relay without loading it into memory.
    #[allow(clippy::too_many_arguments)]
    pub fn upload_file<F>(
        endpoint: &str,
        token: &str,
        local_path: &Path,
        remote_dir: &str,
        remote_name: &str,
        cancel: &AtomicBool,
        lang: Language,
        mut on_progress: F,
    ) -> Result<(), String>
    where
        F: FnMut(u64, u64),
    {
        if cancel.load(Ordering::Relaxed) {
            return Err(tr(lang, "err.cancelled"));
        }
        validate_relay_inputs(endpoint, token, lang)?;

        let file = File::open(local_path).map_err(|e| e.to_string())?;
        let total = file.metadata().map(|m| m.len()).unwrap_or(0);
        let base = normalize_relay_endpoint(endpoint);
        let url = format!(
            "{base}/v1/upload?dir={}&name={}",
            percent_encode_query(remote_dir),
            percent_encode_query(remote_name)
        );
        let agent = Self::build_agent(
            Duration::from_secs(15),
            Duration::from_secs(60),
            None,
        );

        on_progress(0, total);
        let mut reader = ProgressCancelReader {
            inner: file,
            total,
            sent: 0,
            cancel,
            on_progress: &mut on_progress,
        };

        let result = agent
            .put(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", &total.to_string())
            .send(ureq::SendBody::from_reader(&mut reader));

        if cancel.load(Ordering::Relaxed) {
            return Err(tr(lang, "err.cancelled"));
        }

        let mut response = result.map_err(|e| format_transport_error(e, token, lang))?;
        let status = response.status().as_u16();
        let body_text = response
            .body_mut()
            .read_to_string()
            .unwrap_or_default();
        if status == 200 {
            on_progress(total, total);
            return Ok(());
        }
        Err(map_http_status_error(status, &body_text, token, lang))
    }
}

struct ProgressCancelReader<'a, F: FnMut(u64, u64)> {
    inner: File,
    total: u64,
    sent: u64,
    cancel: &'a AtomicBool,
    on_progress: &'a mut F,
}

impl<F: FnMut(u64, u64)> Read for ProgressCancelReader<'_, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.sent = self.sent.saturating_add(n as u64);
            (self.on_progress)(self.sent, self.total);
        }
        Ok(n)
    }
}

pub fn validate_relay_inputs(endpoint: &str, token: &str, lang: Language) -> Result<(), String> {
    if let Some(err) = validate_relay_endpoint(endpoint, lang) {
        return Err(err);
    }
    if token.trim().is_empty() {
        return Err(tr(lang, "err.empty_relay_token"));
    }
    if token.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(tr(lang, "err.invalid_relay_token"));
    }
    Ok(())
}

fn format_transport_error(err: ureq::Error, token: &str, lang: Language) -> String {
    let raw = sanitize_secret(&err.to_string(), token);
    match err {
        ureq::Error::Timeout(_) => tr(lang, "err.relay_timeout"),
        _ => tr_fmt(lang, "err.relay_failed", &[&raw]),
    }
}

fn map_http_status_error(status: u16, body: &str, token: &str, lang: Language) -> String {
    let parsed_code = serde_json::from_str::<RelayErrorBody>(body)
        .ok()
        .map(|b| b.error)
        .unwrap_or_default();

    match status {
        401 => tr(lang, "err.relay_unauthorized"),
        403 => tr(lang, "err.relay_forbidden_dir"),
        502 | 503 | 504 => match parsed_code.as_str() {
            "ftp_auth_failed" => tr(lang, "err.relay_upstream_auth"),
            "ftp_directory_unavailable" => tr(lang, "err.relay_upstream_dir"),
            "ftp_unavailable" => tr(lang, "err.relay_upstream_unavailable"),
            _ => tr_fmt(lang, "err.relay_http_status", &[&status.to_string()]),
        },
        _ => {
            if !parsed_code.is_empty() {
                let safe = sanitize_secret(&parsed_code, token);
                tr_fmt(lang, "err.relay_failed", &[&format!("HTTP {status} ({safe})")])
            } else {
                tr_fmt(lang, "err.relay_http_status", &[&status.to_string()])
            }
        }
    }
}

fn sanitize_secret(input: &str, secret: &str) -> String {
    if secret.is_empty() {
        return input.to_string();
    }
    input.replace(secret, "[redacted]")
}

pub fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            b => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
    out
}
