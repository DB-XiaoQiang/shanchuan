use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use crate::i18n::{tr, tr_fmt, Language};

const CONNECT_ATTEMPT_CAP: Duration = Duration::from_secs(5);
const PASV_CONNECT_CAP: Duration = Duration::from_secs(5);
const PASV_MAX_ATTEMPTS: usize = 3;
const RETRY_PAUSE_CONNECT: Duration = Duration::from_millis(250);
const RETRY_PAUSE_PASV: Duration = Duration::from_millis(150);

#[derive(Debug, Clone)]
pub struct FtpConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
    pub deadline: Option<Instant>,
}

#[derive(Debug)]
pub struct FtpReply {
    pub code: u16,
    pub message: String,
}

/// Minimal, zero-bloat RFC 959 passive FTP client with streaming progress, transient
/// connection/PASV retries, and instant cancellation.
pub struct FtpClient {
    reader: BufReader<TcpStream>,
    peer_ip: IpAddr,
    io_timeout: Duration,
    deadline: Option<Instant>,
}

struct PooledSession {
    key: String,
    client: FtpClient,
    last_used: Instant,
}

/// Thread-safe single-slot keep-alive FTP control session pool for periodic polling.
/// Reusing the authenticated control socket avoids repeated TCP port-21 handshakes against
/// heavily loaded shared corporate FTP servers.
#[derive(Default)]
pub struct FtpSessionPool {
    inner: Mutex<Option<PooledSession>>,
}

impl FtpSessionPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn take(&self, key: &str, max_idle: Duration) -> Option<FtpClient> {
        let mut guard = self.inner.lock().ok()?;
        let session = guard.take()?;
        if session.key == key && session.last_used.elapsed() <= max_idle {
            Some(session.client)
        } else {
            let mut stale = session.client;
            stale.quit();
            None
        }
    }

    pub fn put(&self, key: String, client: FtpClient) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(mut previous) = guard.replace(PooledSession {
                key,
                client,
                last_used: Instant::now(),
            }) {
                previous.client.quit();
            }
        }
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(mut session) = guard.take() {
                session.client.quit();
            }
        }
    }
}

impl Drop for FtpSessionPool {
    fn drop(&mut self) {
        self.clear();
    }
}

impl FtpClient {
    /// Fast TCP reachability probe used by `TransportMode::Auto` before deciding between direct FTP and relay.
    pub fn probe_tcp(host: &str, port: u16, timeout: Duration) -> bool {
        let host = host.trim();
        if host.is_empty() || port == 0 {
            return false;
        }
        let Ok(addrs) = (host, port).to_socket_addrs() else {
            return false;
        };
        let deadline = Instant::now() + timeout;
        for addr in addrs {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if TcpStream::connect_timeout(&addr, remaining).is_ok() {
                return true;
            }
        }
        false
    }

    pub fn connect(config: &FtpConfig, lang: Language) -> Result<Self, String> {
        let never_cancel = AtomicBool::new(false);
        Self::connect_with_cancel(config, &never_cancel, lang)
    }

    pub fn connect_with_cancel(
        config: &FtpConfig,
        cancel: &AtomicBool,
        lang: Language,
    ) -> Result<Self, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err(tr(lang, "err.cancelled"));
        }
        let addr_str = format!("{}:{}", config.host.trim(), config.port);
        let addrs: Vec<SocketAddr> = addr_str
            .to_socket_addrs()
            .map_err(|e| tr_fmt(lang, "err.ftp_failed", &[&e.to_string()]))?
            .collect();
        if addrs.is_empty() {
            return Err(tr_fmt(lang, "err.ftp_failed", &["no address resolved"]));
        }

        // Split the connect budget across fast attempts so a single dropped TCP SYN on a busy
        // shared FTP server recovers in ~4-5s instead of blocking the entire 15s and failing.
        let max_attempts: usize = if config.connect_timeout >= Duration::from_secs(6) {
            3
        } else {
            2
        };
        let connect_budget_end = Instant::now() + config.connect_timeout;
        let effective_limit = match config.deadline {
            Some(d) => d.min(connect_budget_end),
            None => connect_budget_end,
        };

        let mut last_err: Option<String> = None;
        for attempt in 0..max_attempts {
            if cancel.load(Ordering::Relaxed) {
                return Err(tr(lang, "err.cancelled"));
            }
            let now = Instant::now();
            if now >= effective_limit {
                break;
            }
            let remaining = effective_limit - now;
            let remaining_attempts = (max_attempts - attempt) as u32;
            let attempt_timeout = if remaining_attempts <= 1 {
                remaining.min(CONNECT_ATTEMPT_CAP)
            } else {
                (remaining / remaining_attempts)
                    .max(Duration::from_secs(2))
                    .min(CONNECT_ATTEMPT_CAP)
                    .min(remaining)
            };

            let mut connected = None;
            let mut dial_err: Option<io::Error> = None;
            for &addr in &addrs {
                if cancel.load(Ordering::Relaxed) {
                    return Err(tr(lang, "err.cancelled"));
                }
                match TcpStream::connect_timeout(&addr, attempt_timeout) {
                    Ok(stream) => {
                        connected = Some((stream, addr.ip()));
                        break;
                    }
                    Err(e) => dial_err = Some(e),
                }
            }

            let Some((stream, peer_ip)) = connected else {
                let is_transient = dial_err.as_ref().is_some_and(is_transient_io_error);
                last_err = Some(match (dial_err, config.deadline) {
                    (Some(e), Some(_))
                        if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)
                            && Instant::now() >= effective_limit =>
                    {
                        tr(lang, "err.connection_timeout")
                    }
                    (Some(e), _) => tr_fmt(lang, "err.ftp_failed", &[&e.to_string()]),
                    (None, _) => tr_fmt(lang, "err.ftp_failed", &["connect failed"]),
                });
                if !is_transient || attempt + 1 >= max_attempts {
                    break;
                }
                sleep_cancellable(RETRY_PAUSE_CONNECT, cancel);
                continue;
            };

            let handshake_timeout =
                effective_timeout(config.io_timeout.min(Duration::from_secs(15)), config.deadline, lang)?;
            stream
                .set_read_timeout(Some(handshake_timeout))
                .map_err(|e| e.to_string())?;
            stream
                .set_write_timeout(Some(handshake_timeout))
                .map_err(|e| e.to_string())?;

            let mut client = Self {
                reader: BufReader::new(stream),
                peer_ip,
                io_timeout: config.io_timeout,
                deadline: config.deadline,
            };

            match client.handshake_and_login(config, lang) {
                Ok(()) => return Ok(client),
                Err((err, retryable)) => {
                    last_err = Some(err);
                    if !retryable || attempt + 1 >= max_attempts {
                        break;
                    }
                    sleep_cancellable(RETRY_PAUSE_CONNECT, cancel);
                }
            }
        }

        if config.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(tr(lang, "err.connection_timeout"));
        }
        Err(last_err.unwrap_or_else(|| tr_fmt(lang, "err.ftp_failed", &["connect failed"])))
    }

    fn handshake_and_login(
        &mut self,
        config: &FtpConfig,
        lang: Language,
    ) -> Result<(), (String, bool)> {
        // Read 220 banner
        let banner = self
            .read_reply_classified(lang)
            .map_err(|(msg, transient)| (msg, transient))?;
        if banner.code != 220 {
            let retryable = banner.code == 421;
            return Err((
                tr_fmt(
                    lang,
                    "err.ftp_failed",
                    &[&format!("{} {}", banner.code, banner.message)],
                ),
                retryable,
            ));
        }

        // Authenticate
        let user_reply = self
            .command_classified(&format!("USER {}", config.username), lang)
            .map_err(|(msg, transient)| (msg, transient))?;
        if user_reply.code == 331 {
            let pass_reply = self
                .command_classified(&format!("PASS {}", config.password), lang)
                .map_err(|(msg, transient)| (msg, transient))?;
            if pass_reply.code != 230 {
                let retryable = pass_reply.code == 421;
                return Err((
                    tr_fmt(
                        lang,
                        "err.ftp_failed",
                        &[&format!("{} {}", pass_reply.code, pass_reply.message)],
                    ),
                    retryable,
                ));
            }
        } else if user_reply.code != 230 {
            let retryable = user_reply.code == 421;
            return Err((
                tr_fmt(
                    lang,
                    "err.ftp_failed",
                    &[&format!("{} {}", user_reply.code, user_reply.message)],
                ),
                retryable,
            ));
        }

        // Best-effort UTF-8 and binary mode
        let _ = self.command("OPTS UTF8 ON", lang);
        let type_reply = self
            .command_classified("TYPE I", lang)
            .map_err(|(msg, transient)| (msg, transient))?;
        if type_reply.code != 200 {
            return Err((
                tr_fmt(
                    lang,
                    "err.ftp_failed",
                    &[&format!("{} {}", type_reply.code, type_reply.message)],
                ),
                type_reply.code == 421,
            ));
        }
        Ok(())
    }

    pub fn cwd(&mut self, dir: &str, lang: Language) -> Result<(), String> {
        let reply = self.command(&format!("CWD {dir}"), lang)?;
        if reply.code == 250 {
            Ok(())
        } else {
            Err(tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!("CWD {dir} -> {} {}", reply.code, reply.message)],
            ))
        }
    }

    pub fn ensure_directory(&mut self, dir: &str, lang: Language) -> Result<(), String> {
        if self.cwd(dir, lang).is_ok() {
            return Ok(());
        }
        let mut current = String::new();
        for segment in dir.split('/').filter(|s| !s.is_empty()) {
            current.push('/');
            current.push_str(segment);
            if self.cwd(&current, lang).is_err() {
                let mkd = self.command(&format!("MKD {current}"), lang)?;
                if mkd.code != 257 && mkd.code != 250 {
                    // Retry CWD in case another client created it concurrently.
                    self.cwd(&current, lang)?;
                }
            }
        }
        Ok(())
    }

    pub fn nlst(&mut self, dir: &str, lang: Language) -> Result<Vec<String>, String> {
        let never_cancel = AtomicBool::new(false);
        self.nlst_with_cancel(dir, &never_cancel, lang)
    }

    pub fn nlst_with_cancel(
        &mut self,
        dir: &str,
        cancel: &AtomicBool,
        lang: Language,
    ) -> Result<Vec<String>, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err(tr(lang, "err.cancelled"));
        }
        let mut data = self.open_pasv_with_cancel(cancel, lang)?;
        let reply = self.command(&format!("NLST {dir}"), lang)?;
        if reply.code == 550 {
            drop(data);
            return Ok(Vec::new());
        }
        if reply.code != 125 && reply.code != 150 {
            drop(data);
            return Err(tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!("NLST -> {} {}", reply.code, reply.message)],
            ));
        }

        let mut bytes = Vec::new();
        data.read_to_end(&mut bytes)
            .map_err(|e| tr_fmt(lang, "err.ftp_failed", &[&e.to_string()]))?;
        drop(data);

        let done = self.read_reply(lang)?;
        if done.code != 226 && done.code != 250 {
            return Err(tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!("NLST done -> {} {}", done.code, done.message)],
            ));
        }

        let text = String::from_utf8_lossy(&bytes);
        Ok(text
            .lines()
            .map(|l| l.trim_end_matches('\r').trim().to_string())
            .filter(|l| !l.is_empty())
            .collect())
    }

    pub fn upload_file<F>(
        &mut self,
        local_path: &Path,
        remote_dir: &str,
        remote_name: &str,
        cancel: &AtomicBool,
        lang: Language,
        on_progress: F,
    ) -> Result<(), String>
    where
        F: FnMut(u64, u64),
    {
        let mut input = File::open(local_path).map_err(|e| e.to_string())?;
        let total = input.metadata().map(|m| m.len()).unwrap_or(0);
        self.upload_reader_with_ready(
            &mut input,
            Some(total),
            remote_dir,
            remote_name,
            cancel,
            lang,
            || Ok(()),
            on_progress,
        )?;
        Ok(())
    }

    /// Streams bytes from any `Read` source directly into FTP `STOR` without touching local disk.
    /// `on_ready` runs immediately after FTP accepts `STOR` (`125`/`150`), allowing callers (such as
    /// the HTTP relay server) to emit `100 Continue` only once the upstream FTP channel is ready.
    #[allow(clippy::too_many_arguments)]
    pub fn upload_reader_with_ready<R, Ready, Progress>(
        &mut self,
        reader: &mut R,
        expected_size: Option<u64>,
        remote_dir: &str,
        remote_name: &str,
        cancel: &AtomicBool,
        lang: Language,
        on_ready: Ready,
        mut on_progress: Progress,
    ) -> Result<u64, String>
    where
        R: Read,
        Ready: FnOnce() -> Result<(), String>,
        Progress: FnMut(u64, u64),
    {
        if cancel.load(Ordering::Relaxed) {
            return Err(tr(lang, "err.cancelled"));
        }
        self.ensure_directory(remote_dir, lang)?;
        self.cwd(remote_dir, lang)?;

        let total = expected_size.unwrap_or(0);
        let mut data = self.open_pasv_with_cancel(cancel, lang)?;
        let reply = self.command(&format!("STOR {remote_name}"), lang)?;
        if reply.code != 125 && reply.code != 150 {
            drop(data);
            return Err(tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!(
                    "STOR {remote_name} -> {} {}",
                    reply.code, reply.message
                )],
            ));
        }

        if let Err(err) = on_ready() {
            drop(data);
            return Err(err);
        }

        let mut buf = vec![0u8; 64 * 1024];
        let mut sent = 0u64;
        on_progress(0, total);
        loop {
            if cancel.load(Ordering::Relaxed) {
                drop(data);
                return Err(tr(lang, "err.cancelled"));
            }
            let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            data.write_all(&buf[..n])
                .map_err(|e| tr_fmt(lang, "err.ftp_failed", &[&e.to_string()]))?;
            sent = sent.saturating_add(n as u64);
            on_progress(sent, total);
        }
        if let Some(expected) = expected_size {
            if sent != expected {
                drop(data);
                return Err(tr_fmt(
                    lang,
                    "err.ftp_failed",
                    &[&format!(
                        "incomplete upload stream for {remote_name}: expected {expected} bytes, got {sent}"
                    )],
                ));
            }
        }
        data.flush()
            .map_err(|e| tr_fmt(lang, "err.ftp_failed", &[&e.to_string()]))?;
        drop(data);

        let done = self.read_reply(lang)?;
        if done.code != 226 && done.code != 250 {
            return Err(tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!(
                    "STOR {remote_name} done -> {} {}",
                    done.code, done.message
                )],
            ));
        }
        on_progress(expected_size.unwrap_or(sent), expected_size.unwrap_or(sent));
        Ok(sent)
    }

    /// Queries the byte size of a remote file via RFC 3659 `SIZE`.
    /// Returns `None` if the server does not implement `SIZE` or does not report a valid size.
    pub fn file_size(&mut self, remote_path: &str, lang: Language) -> Option<u64> {
        let reply = self.command(&format!("SIZE {remote_path}"), lang).ok()?;
        if reply.code == 213 {
            reply
                .message
                .split_whitespace()
                .next()
                .and_then(|token| token.parse::<u64>().ok())
        } else {
            None
        }
    }

    pub fn download_file(
        &mut self,
        remote_path: &str,
        local_path: &Path,
        cancel: &AtomicBool,
        lang: Language,
    ) -> Result<u64, String> {
        self.download_file_with_progress(remote_path, local_path, cancel, lang, |_| {})
    }

    pub fn download_file_with_progress<F>(
        &mut self,
        remote_path: &str,
        local_path: &Path,
        cancel: &AtomicBool,
        lang: Language,
        on_progress: F,
    ) -> Result<u64, String>
    where
        F: FnMut(u64),
    {
        self.download_file_bounded(
            remote_path,
            local_path,
            u64::MAX,
            cancel,
            lang,
            on_progress,
        )
    }

    pub fn download_file_bounded<F>(
        &mut self,
        remote_path: &str,
        local_path: &Path,
        max_bytes: u64,
        cancel: &AtomicBool,
        lang: Language,
        mut on_progress: F,
    ) -> Result<u64, String>
    where
        F: FnMut(u64),
    {
        if cancel.load(Ordering::Relaxed) {
            return Err(tr(lang, "err.cancelled"));
        }
        let mut data = self.open_pasv_with_cancel(cancel, lang)?;
        let reply = self.command(&format!("RETR {remote_path}"), lang)?;
        if reply.code != 125 && reply.code != 150 {
            drop(data);
            return Err(tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!(
                    "RETR {remote_path} -> {} {}",
                    reply.code, reply.message
                )],
            ));
        }

        let mut out = File::create(local_path).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        on_progress(0);
        loop {
            if cancel.load(Ordering::Relaxed) {
                drop(data);
                return Err(tr(lang, "err.cancelled"));
            }
            let n = data
                .read(&mut buf)
                .map_err(|e| tr_fmt(lang, "err.ftp_failed", &[&e.to_string()]))?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > max_bytes {
                drop(data);
                return Err(tr(lang, "err.update_size_exceeded"));
            }
            out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            on_progress(total);
        }
        out.flush().map_err(|e| e.to_string())?;
        drop(data);

        let done = self.read_reply(lang)?;
        if done.code != 226 && done.code != 250 {
            return Err(tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!(
                    "RETR {remote_path} done -> {} {}",
                    done.code, done.message
                )],
            ));
        }
        on_progress(total);
        Ok(total)
    }

    /// Returns Ok(true) if deleted, Ok(false) if already absent (550), Err otherwise.
    pub fn delete_file(&mut self, remote_path: &str, lang: Language) -> Result<bool, String> {
        let reply = self.command(&format!("DELE {remote_path}"), lang)?;
        if reply.code == 250 {
            Ok(true)
        } else if reply.code == 550 {
            Ok(false)
        } else {
            Err(tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!(
                    "DELE {remote_path} -> {} {}",
                    reply.code, reply.message
                )],
            ))
        }
    }

    pub fn quit(&mut self) {
        let _ = self.write_line("QUIT");
    }

    fn open_pasv_with_cancel(
        &mut self,
        cancel: &AtomicBool,
        lang: Language,
    ) -> Result<TcpStream, String> {
        let mut last_err: Option<String> = None;
        for attempt in 0..PASV_MAX_ATTEMPTS {
            if cancel.load(Ordering::Relaxed) {
                return Err(tr(lang, "err.cancelled"));
            }
            let reply = self.command("PASV", lang)?;
            if reply.code != 227 {
                return Err(tr_fmt(
                    lang,
                    "err.ftp_failed",
                    &[&format!("PASV -> {} {}", reply.code, reply.message)],
                ));
            }
            let (_advertised_ip, port) = parse_pasv_response(&reply.message, self.peer_ip)
                .ok_or_else(|| {
                    tr_fmt(
                        lang,
                        "err.ftp_failed",
                        &[&format!("invalid PASV: {}", reply.message)],
                    )
                })?;
            // Always connect to the control peer IP (matching `curl --ftp-skip-pasv-ip` and
            // FluentFTP AutoPassive) so corporate NAT/gateways never redirect to an unroutable IP.
            let addr = SocketAddr::new(self.peer_ip, port);
            let connect_timeout =
                effective_timeout(self.io_timeout.min(PASV_CONNECT_CAP), self.deadline, lang)?;
            match TcpStream::connect_timeout(&addr, connect_timeout) {
                Ok(stream) => {
                    let io_timeout = effective_timeout(self.io_timeout, self.deadline, lang)?;
                    stream
                        .set_read_timeout(Some(io_timeout))
                        .map_err(|e| e.to_string())?;
                    stream
                        .set_write_timeout(Some(io_timeout))
                        .map_err(|e| e.to_string())?;
                    return Ok(stream);
                }
                Err(err) => {
                    last_err = Some(tr_fmt(lang, "err.ftp_failed", &[&err.to_string()]));
                    if !is_transient_io_error(&err) || attempt + 1 >= PASV_MAX_ATTEMPTS {
                        break;
                    }
                    sleep_cancellable(RETRY_PAUSE_PASV, cancel);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| tr_fmt(lang, "err.ftp_failed", &["PASV connect failed"])))
    }

    fn command(&mut self, cmd: &str, lang: Language) -> Result<FtpReply, String> {
        self.command_classified(cmd, lang).map_err(|(msg, _)| msg)
    }

    fn command_classified(
        &mut self,
        cmd: &str,
        lang: Language,
    ) -> Result<FtpReply, (String, bool)> {
        let timeout = effective_timeout(self.io_timeout, self.deadline, lang)
            .map_err(|e| (e, false))?;
        self.reader
            .get_ref()
            .set_read_timeout(Some(timeout))
            .map_err(|e| (e.to_string(), false))?;
        self.reader
            .get_ref()
            .set_write_timeout(Some(timeout))
            .map_err(|e| (e.to_string(), false))?;
        self.write_line(cmd)
            .map_err(|e| (tr_fmt(lang, "err.ftp_failed", &[&e.to_string()]), is_transient_io_error(&e)))?;
        self.read_reply_classified(lang)
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let stream = self.reader.get_mut();
        stream.write_all(line.as_bytes())?;
        stream.write_all(b"\r\n")?;
        stream.flush()
    }

    fn read_reply(&mut self, lang: Language) -> Result<FtpReply, String> {
        self.read_reply_classified(lang).map_err(|(msg, _)| msg)
    }

    fn read_reply_classified(&mut self, lang: Language) -> Result<FtpReply, (String, bool)> {
        let mut first_line = String::new();
        let n = self
            .reader
            .read_line(&mut first_line)
            .map_err(|e| (map_io_timeout(&e, self.deadline, lang), is_transient_io_error(&e)))?;
        if n == 0 {
            return Err((tr_fmt(lang, "err.ftp_failed", &["connection closed"]), true));
        }
        let trimmed = first_line.trim_end_matches(['\r', '\n']);
        if trimmed.len() < 3 {
            return Err((
                tr_fmt(
                    lang,
                    "err.ftp_failed",
                    &[&format!("malformed reply: {trimmed}")],
                ),
                false,
            ));
        }
        let code: u16 = trimmed[..3].parse().map_err(|_| {
            (
                tr_fmt(
                    lang,
                    "err.ftp_failed",
                    &[&format!("malformed code: {trimmed}")],
                ),
                false,
            )
        })?;
        let mut message = trimmed.get(4..).unwrap_or("").to_string();

        // Multi-line FTP reply: `NNN-...` continues until `NNN ...`
        if trimmed.as_bytes().get(3) == Some(&b'-') {
            let end_prefix = format!("{code:03} ");
            loop {
                let mut line = String::new();
                let read = self.reader.read_line(&mut line).map_err(|e| {
                    (
                        map_io_timeout(&e, self.deadline, lang),
                        is_transient_io_error(&e),
                    )
                })?;
                if read == 0 {
                    break;
                }
                let t = line.trim_end_matches(['\r', '\n']);
                if !message.is_empty() {
                    message.push('\n');
                }
                message.push_str(t);
                if t.starts_with(&end_prefix) {
                    break;
                }
            }
        }
        Ok(FtpReply { code, message })
    }
}

fn is_transient_io_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::Interrupted
    ) || matches!(err.raw_os_error(), Some(10053 | 10054 | 10060 | 10061))
}

fn sleep_cancellable(duration: Duration, cancel: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline && !cancel.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn effective_timeout(
    base: Duration,
    deadline: Option<Instant>,
    lang: Language,
) -> Result<Duration, String> {
    match deadline {
        Some(limit) => {
            let now = Instant::now();
            if now >= limit {
                return Err(tr(lang, "err.connection_timeout"));
            }
            Ok(base.min(limit - now))
        }
        None => Ok(base),
    }
}

fn map_io_timeout(err: &io::Error, deadline: Option<Instant>, lang: Language) -> String {
    if deadline.is_some()
        && matches!(
            err.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        )
    {
        return tr(lang, "err.connection_timeout");
    }
    tr_fmt(lang, "err.ftp_failed", &[&err.to_string()])
}

fn parse_pasv_response(msg: &str, peer_ip: IpAddr) -> Option<(IpAddr, u16)> {
    let start = msg.find('(')?;
    let end = msg[start + 1..].find(')')? + start + 1;
    let nums: Vec<u8> = msg[start + 1..end]
        .split(',')
        .map(|s| s.trim().parse::<u8>().ok())
        .collect::<Option<Vec<_>>>()?;
    if nums.len() != 6 {
        return None;
    }
    let port = ((nums[4] as u16) << 8) | (nums[5] as u16);
    let advertised = Ipv4Addr::new(nums[0], nums[1], nums[2], nums[3]);
    let ip = if advertised.is_unspecified() {
        peer_ip
    } else {
        IpAddr::V4(advertised)
    };
    Some((ip, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pasv_correctly() {
        let peer = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (ip, port) =
            parse_pasv_response("Entering Passive Mode (127,0,0,1,195,80).", peer).unwrap();
        assert_eq!(ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(port, 195 * 256 + 80);

        let (ip2, port2) =
            parse_pasv_response("Entering Passive Mode (0,0,0,0,10,1).", peer).unwrap();
        assert_eq!(ip2, peer);
        assert_eq!(port2, 2561);
    }
}
