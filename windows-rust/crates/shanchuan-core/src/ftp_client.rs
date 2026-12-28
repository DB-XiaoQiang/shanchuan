use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::i18n::{tr, tr_fmt, Language};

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

/// Minimal, zero-bloat RFC 959 passive FTP client with streaming progress and instant cancellation.
pub struct FtpClient {
    reader: BufReader<TcpStream>,
    peer_ip: IpAddr,
    io_timeout: Duration,
    deadline: Option<Instant>,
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
        let addr_str = format!("{}:{}", config.host.trim(), config.port);
        let addrs: Vec<SocketAddr> = addr_str
            .to_socket_addrs()
            .map_err(|e| tr_fmt(lang, "err.ftp_failed", &[&e.to_string()]))?
            .collect();
        if addrs.is_empty() {
            return Err(tr_fmt(lang, "err.ftp_failed", &["no address resolved"]));
        }

        let mut last_err = None;
        let mut connected = None;
        for addr in addrs {
            let timeout = effective_timeout(config.connect_timeout, config.deadline, lang)?;
            match TcpStream::connect_timeout(&addr, timeout) {
                Ok(stream) => {
                    connected = Some((stream, addr.ip()));
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }

        let (stream, peer_ip) = match connected {
            Some(v) => v,
            None => {
                let msg = last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "connect failed".to_string());
                return Err(tr_fmt(lang, "err.ftp_failed", &[&msg]));
            }
        };

        let timeout = effective_timeout(config.io_timeout, config.deadline, lang)?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|e| e.to_string())?;

        let mut client = Self {
            reader: BufReader::new(stream),
            peer_ip,
            io_timeout: config.io_timeout,
            deadline: config.deadline,
        };

        // Read 220 banner
        let banner = client.read_reply(lang)?;
        if banner.code != 220 {
            return Err(tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!("{} {}", banner.code, banner.message)],
            ));
        }

        // Authenticate
        let user_reply = client.command(&format!("USER {}", config.username), lang)?;
        if user_reply.code == 331 {
            let pass_reply = client.command(&format!("PASS {}", config.password), lang)?;
            if pass_reply.code != 230 {
                return Err(tr_fmt(
                    lang,
                    "err.ftp_failed",
                    &[&format!("{} {}", pass_reply.code, pass_reply.message)],
                ));
            }
        } else if user_reply.code != 230 {
            return Err(tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!("{} {}", user_reply.code, user_reply.message)],
            ));
        }

        // Best-effort UTF-8 and binary mode
        let _ = client.command("OPTS UTF8 ON", lang);
        let type_reply = client.command("TYPE I", lang)?;
        if type_reply.code != 200 {
            return Err(tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!("{} {}", type_reply.code, type_reply.message)],
            ));
        }

        Ok(client)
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
        let mut data = self.open_pasv(lang)?;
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
        let mut data = self.open_pasv(lang)?;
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
        let mut data = self.open_pasv(lang)?;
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

    fn open_pasv(&mut self, lang: Language) -> Result<TcpStream, String> {
        let reply = self.command("PASV", lang)?;
        if reply.code != 227 {
            return Err(tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!("PASV -> {} {}", reply.code, reply.message)],
            ));
        }
        let (ip, port) = parse_pasv_response(&reply.message, self.peer_ip).ok_or_else(|| {
            tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!("invalid PASV: {}", reply.message)],
            )
        })?;
        let addr = SocketAddr::new(ip, port);
        let timeout = effective_timeout(self.io_timeout, self.deadline, lang)?;
        let stream = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| tr_fmt(lang, "err.ftp_failed", &[&e.to_string()]))?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|e| e.to_string())?;
        Ok(stream)
    }

    fn command(&mut self, cmd: &str, lang: Language) -> Result<FtpReply, String> {
        let timeout = effective_timeout(self.io_timeout, self.deadline, lang)?;
        self.reader
            .get_ref()
            .set_read_timeout(Some(timeout))
            .map_err(|e| e.to_string())?;
        self.reader
            .get_ref()
            .set_write_timeout(Some(timeout))
            .map_err(|e| e.to_string())?;
        self.write_line(cmd)
            .map_err(|e| tr_fmt(lang, "err.ftp_failed", &[&e.to_string()]))?;
        self.read_reply(lang)
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let stream = self.reader.get_mut();
        stream.write_all(line.as_bytes())?;
        stream.write_all(b"\r\n")?;
        stream.flush()
    }

    fn read_reply(&mut self, lang: Language) -> Result<FtpReply, String> {
        let mut first_line = String::new();
        let n = self
            .reader
            .read_line(&mut first_line)
            .map_err(|e| map_io_timeout(e, self.deadline, lang))?;
        if n == 0 {
            return Err(tr_fmt(lang, "err.ftp_failed", &["connection closed"]));
        }
        let trimmed = first_line.trim_end_matches(['\r', '\n']);
        if trimmed.len() < 3 {
            return Err(tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!("malformed reply: {trimmed}")],
            ));
        }
        let code: u16 = trimmed[..3].parse().map_err(|_| {
            tr_fmt(
                lang,
                "err.ftp_failed",
                &[&format!("malformed code: {trimmed}")],
            )
        })?;
        let mut message = trimmed.get(4..).unwrap_or("").to_string();

        // Multi-line FTP reply: `NNN-...` continues until `NNN ...`
        if trimmed.as_bytes().get(3) == Some(&b'-') {
            let end_prefix = format!("{code:03} ");
            loop {
                let mut line = String::new();
                let read = self
                    .reader
                    .read_line(&mut line)
                    .map_err(|e| map_io_timeout(e, self.deadline, lang))?;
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

fn map_io_timeout(err: io::Error, deadline: Option<Instant>, lang: Language) -> String {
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
