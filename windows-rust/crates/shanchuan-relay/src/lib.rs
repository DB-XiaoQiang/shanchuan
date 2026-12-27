use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::json;
use shanchuan_core::ftp_client::{FtpClient, FtpConfig};
use shanchuan_core::i18n::Language;
use shanchuan_core::models::{validate_protocol_name, validate_remote_directory};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADER_LINES: usize = 128;

#[derive(Debug, Clone)]
pub struct RelayServerConfig {
    pub bind_addr: String,
    pub allow_any_bind: bool,
    pub auth_token: String,
    pub ftp_host: String,
    pub ftp_port: u16,
    pub ftp_username: String,
    pub ftp_password: String,
    pub default_dir: String,
    pub allowed_dir_prefixes: Vec<String>,
    pub max_concurrent_uploads: usize,
    pub ftp_connect_timeout: Duration,
    pub ftp_io_timeout: Duration,
}

impl RelayServerConfig {
    pub fn validate(&self) -> Result<(), String> {
        let addr: SocketAddr = self
            .bind_addr
            .parse()
            .map_err(|e| format!("invalid bind address '{}': {e}", self.bind_addr))?;
        if !self.allow_any_bind && addr.ip().is_unspecified() {
            return Err(
                "refusing to bind to 0.0.0.0 / :: without SHANCHUAN_RELAY_ALLOW_ANY_BIND=true; bind to the Tailscale IP or 127.0.0.1 instead".to_string(),
            );
        }
        if self.auth_token.trim().is_empty()
            || self
                .auth_token
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err("SHANCHUAN_RELAY_TOKEN must be non-empty and contain no whitespace/control characters".to_string());
        }
        if self.ftp_host.trim().is_empty() || self.ftp_port == 0 {
            return Err("SHANCHUAN_FTP_HOST and valid SHANCHUAN_FTP_PORT are required".to_string());
        }
        if self.ftp_username.is_empty() || self.ftp_password.is_empty() {
            return Err("SHANCHUAN_FTP_USER and SHANCHUAN_FTP_PASSWORD are required".to_string());
        }
        if let Some(err) = validate_remote_directory(&self.default_dir, Language::En) {
            return Err(format!("invalid default_dir '{}': {err}", self.default_dir));
        }
        if self.allowed_dir_prefixes.is_empty() {
            return Err("at least one allowed FTP directory prefix is required".to_string());
        }
        for prefix in &self.allowed_dir_prefixes {
            if let Some(err) = validate_remote_directory(prefix, Language::En) {
                return Err(format!("invalid allowed_dir_prefix '{prefix}': {err}"));
            }
        }
        Ok(())
    }

    pub fn normalized_allowed_prefixes(&self) -> Vec<String> {
        self.allowed_dir_prefixes
            .iter()
            .map(|p| normalize_dir(p))
            .collect()
    }
}

pub struct RelayServerHandle {
    pub addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl RelayServerHandle {
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake up blocking accept if needed.
        let wake_ip = match self.addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            other => other,
        };
        let _ = TcpStream::connect_timeout(
            &SocketAddr::new(wake_ip, self.addr.port()),
            Duration::from_millis(200),
        );
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for RelayServerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

struct ServerState {
    config: RelayServerConfig,
    allowed_prefixes: Vec<String>,
    active_uploads: AtomicUsize,
}

/// Starts the relay server in a background thread and returns its bound address & stop handle.
pub fn spawn_relay_server(config: RelayServerConfig) -> Result<RelayServerHandle, String> {
    config.validate()?;
    let listener = TcpListener::bind(&config.bind_addr)
        .map_err(|e| format!("failed to bind '{}': {e}", config.bind_addr))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("failed to inspect local_addr: {e}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let allowed_prefixes = config.normalized_allowed_prefixes();
    let state = Arc::new(ServerState {
        config,
        allowed_prefixes,
        active_uploads: AtomicUsize::new(0),
    });

    let join = thread::spawn(move || {
        accept_loop(listener, state, stop_bg);
    });

    Ok(RelayServerHandle {
        addr,
        stop,
        join: Some(join),
    })
}

/// Runs the relay server in the foreground until terminated.
pub fn run_relay_server_blocking(config: RelayServerConfig) -> Result<(), String> {
    config.validate()?;
    let listener = TcpListener::bind(&config.bind_addr)
        .map_err(|e| format!("failed to bind '{}': {e}", config.bind_addr))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("failed to inspect local_addr: {e}"))?;
    let allowed_prefixes = config.normalized_allowed_prefixes();
    eprintln!(
        "[shanchuan-relay] listening on http://{addr} -> ftp://{}:{} (allowed dirs: {})",
        config.ftp_host,
        config.ftp_port,
        allowed_prefixes.join(", ")
    );
    let state = Arc::new(ServerState {
        config,
        allowed_prefixes,
        active_uploads: AtomicUsize::new(0),
    });
    let stop = Arc::new(AtomicBool::new(false));
    accept_loop(listener, state, stop);
    Ok(())
}

fn accept_loop(listener: TcpListener, state: Arc<ServerState>, stop: Arc<AtomicBool>) {
    for incoming in listener.incoming() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let Ok(stream) = incoming else {
            continue;
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let state = Arc::clone(&state);
        let stop_conn = Arc::clone(&stop);
        thread::spawn(move || {
            handle_connection(stream, &state, &stop_conn);
        });
    }
}

fn handle_connection(stream: TcpStream, state: &ServerState, stop: &AtomicBool) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));

    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::with_capacity(64 * 1024, stream);

    let req = match read_request_head(&mut reader) {
        Ok(Some(r)) => r,
        Ok(None) => return,
        Err((status, code)) => {
            let _ = write_json_response(&mut writer, status, &json!({ "error": code }));
            return;
        }
    };

    if !verify_bearer_auth(&req.headers, &state.config.auth_token) {
        let _ = write_json_response(&mut writer, 401, &json!({ "error": "unauthorized" }));
        return;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/health") => handle_health(&req, state, &mut writer),
        ("PUT", "/v1/upload") => handle_upload(&req, state, &mut reader, &mut writer, stop),
        (_, "/v1/health" | "/v1/upload") => {
            let _ = write_json_response(&mut writer, 405, &json!({ "error": "method_not_allowed" }));
        }
        _ => {
            let _ = write_json_response(&mut writer, 404, &json!({ "error": "not_found" }));
        }
    }
}

fn handle_health(req: &RequestHead, state: &ServerState, writer: &mut TcpStream) {
    let raw_dir = req
        .query
        .get("dir")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.config.default_dir);

    if validate_remote_directory(raw_dir, Language::En).is_some() {
        let _ = write_json_response(writer, 400, &json!({ "error": "invalid_directory" }));
        return;
    }
    let dir = normalize_dir(raw_dir);
    if !is_dir_allowed(&dir, &state.allowed_prefixes) {
        let _ = write_json_response(writer, 403, &json!({ "error": "forbidden_directory" }));
        return;
    }

    let ftp_cfg = FtpConfig {
        host: state.config.ftp_host.clone(),
        port: state.config.ftp_port,
        username: state.config.ftp_username.clone(),
        password: state.config.ftp_password.clone(),
        connect_timeout: state.config.ftp_connect_timeout.min(Duration::from_secs(8)),
        io_timeout: state.config.ftp_io_timeout.min(Duration::from_secs(8)),
        deadline: Some(std::time::Instant::now() + Duration::from_secs(12)),
    };

    let mut client = match FtpClient::connect(&ftp_cfg, Language::En) {
        Ok(c) => c,
        Err(err) => {
            let code = classify_ftp_error(&err, false);
            let _ = write_json_response(writer, 502, &json!({ "error": code }));
            return;
        }
    };

    if let Err(err) = client.cwd(&dir, Language::En) {
        client.quit();
        let code = classify_ftp_error(&err, true);
        let _ = write_json_response(writer, 502, &json!({ "error": code }));
        return;
    }
    client.quit();
    let _ = write_json_response(
        writer,
        200,
        &json!({ "status": "ok", "directory": dir }),
    );
}

fn handle_upload(
    req: &RequestHead,
    state: &ServerState,
    reader: &mut BufReader<TcpStream>,
    writer: &mut TcpStream,
    stop: &AtomicBool,
) {
    let Some(raw_dir) = req.query.get("dir").filter(|s| !s.is_empty()) else {
        let _ = write_json_response(writer, 400, &json!({ "error": "missing_directory" }));
        return;
    };
    let Some(name) = req.query.get("name").filter(|s| !s.is_empty()) else {
        let _ = write_json_response(writer, 400, &json!({ "error": "missing_name" }));
        return;
    };

    if validate_remote_directory(raw_dir, Language::En).is_some() {
        let _ = write_json_response(writer, 400, &json!({ "error": "invalid_directory" }));
        return;
    }
    let dir = normalize_dir(raw_dir);
    if !is_dir_allowed(&dir, &state.allowed_prefixes) {
        let _ = write_json_response(writer, 403, &json!({ "error": "forbidden_directory" }));
        return;
    }
    if validate_protocol_name(name, Language::En).is_some() {
        let _ = write_json_response(writer, 400, &json!({ "error": "invalid_name" }));
        return;
    }

    let is_chunked = req
        .headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let content_length: Option<u64> = if is_chunked {
        None
    } else {
        match req.headers.get("content-length") {
            Some(v) => match v.trim().parse::<u64>() {
                Ok(n) => Some(n),
                Err(_) => {
                    let _ = write_json_response(
                        writer,
                        400,
                        &json!({ "error": "invalid_content_length" }),
                    );
                    return;
                }
            },
            None => {
                let _ = write_json_response(
                    writer,
                    411,
                    &json!({ "error": "length_required" }),
                );
                return;
            }
        }
    };

    let expect_continue = req
        .headers
        .get("expect")
        .is_some_and(|v| v.to_ascii_lowercase().contains("100-continue"));

    let _slot = match UploadSlot::try_acquire(
        &state.active_uploads,
        state.config.max_concurrent_uploads.max(1),
    ) {
        Some(s) => s,
        None => {
            let _ = write_json_response(writer, 503, &json!({ "error": "busy" }));
            return;
        }
    };

    let ftp_cfg = FtpConfig {
        host: state.config.ftp_host.clone(),
        port: state.config.ftp_port,
        username: state.config.ftp_username.clone(),
        password: state.config.ftp_password.clone(),
        connect_timeout: state.config.ftp_connect_timeout,
        io_timeout: state.config.ftp_io_timeout,
        deadline: None,
    };

    let mut client = match FtpClient::connect(&ftp_cfg, Language::En) {
        Ok(c) => c,
        Err(err) => {
            let code = classify_ftp_error(&err, false);
            let _ = write_json_response(writer, 502, &json!({ "error": code }));
            return;
        }
    };

    let on_ready = || -> Result<(), String> {
        if expect_continue {
            writer
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                .map_err(|e| e.to_string())?;
            writer.flush().map_err(|e| e.to_string())?;
        }
        Ok(())
    };

    let upload_result = if is_chunked {
        let mut chunked = ChunkedBodyReader::new(reader);
        client.upload_reader_with_ready(
            &mut chunked,
            None,
            &dir,
            name,
            stop,
            Language::En,
            on_ready,
            |_, _| {},
        )
    } else {
        let expected = content_length.unwrap_or(0);
        let mut limited = reader.take(expected);
        client.upload_reader_with_ready(
            &mut limited,
            Some(expected),
            &dir,
            name,
            stop,
            Language::En,
            on_ready,
            |_, _| {},
        )
    };

    match upload_result {
        Ok(bytes) => {
            client.quit();
            eprintln!("[shanchuan-relay] uploaded {dir}/{name} ({bytes} bytes)");
            let _ = write_json_response(
                writer,
                200,
                &json!({ "status": "ok", "bytes": bytes }),
            );
        }
        Err(err) => {
            client.quit();
            eprintln!("[shanchuan-relay] upload failed for {dir}/{name}");
            let status = if err.contains("incomplete upload stream") {
                400
            } else {
                502
            };
            let code = if status == 400 {
                "incomplete_stream"
            } else {
                classify_ftp_error(&err, true)
            };
            let _ = write_json_response(writer, status, &json!({ "error": code }));
        }
    }
}

struct UploadSlot<'a> {
    counter: &'a AtomicUsize,
}

impl<'a> UploadSlot<'a> {
    fn try_acquire(counter: &'a AtomicUsize, max: usize) -> Option<Self> {
        let mut current = counter.load(Ordering::Acquire);
        loop {
            if current >= max {
                return None;
            }
            match counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self { counter }),
                Err(next) => current = next,
            }
        }
    }
}

impl Drop for UploadSlot<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

struct RequestHead {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
}

fn read_request_head(
    reader: &mut BufReader<TcpStream>,
) -> Result<Option<RequestHead>, (u16, &'static str)> {
    let mut total_bytes = 0usize;
    let mut request_line = String::new();
    let n = read_bounded_line(reader, &mut request_line, MAX_HEADER_BYTES)
        .map_err(|_| (400u16, "bad_request"))?;
    if n == 0 {
        return Ok(None);
    }
    total_bytes += n;
    let line = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = line.split_whitespace();
    let Some(method) = parts.next() else {
        return Err((400, "bad_request"));
    };
    let Some(target) = parts.next() else {
        return Err((400, "bad_request"));
    };
    let Some(version) = parts.next() else {
        return Err((400, "bad_request"));
    };
    if !version.starts_with("HTTP/1.") {
        return Err((505, "http_version_not_supported"));
    }

    let (raw_path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };
    let mut query = HashMap::new();
    if let Some(q) = raw_query {
        for pair in q.split('&').filter(|s| !s.is_empty()) {
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            let dk = percent_decode(k).map_err(|_| (400u16, "invalid_query"))?;
            let dv = percent_decode(v).map_err(|_| (400u16, "invalid_query"))?;
            query.insert(dk, dv);
        }
    }

    let mut headers = HashMap::new();
    let mut header_count = 0usize;
    loop {
        if header_count >= MAX_HEADER_LINES {
            return Err((431, "headers_too_large"));
        }
        let mut hline = String::new();
        let remaining = MAX_HEADER_BYTES.saturating_sub(total_bytes);
        if remaining == 0 {
            return Err((431, "headers_too_large"));
        }
        let m = read_bounded_line(reader, &mut hline, remaining)
            .map_err(|_| (431u16, "headers_too_large"))?;
        if m == 0 {
            return Err((400, "unexpected_eof"));
        }
        total_bytes += m;
        let trimmed = hline.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        header_count += 1;
        if let Some((name, val)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_string());
        } else {
            return Err((400, "malformed_header"));
        }
    }

    Ok(Some(RequestHead {
        method: method.to_string(),
        path: raw_path.to_string(),
        query,
        headers,
    }))
}

fn read_bounded_line(
    reader: &mut BufReader<TcpStream>,
    out: &mut String,
    max_bytes: usize,
) -> io::Result<usize> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len() + take > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "header line too long",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        } else {
            let len = available.len();
            if buf.len() + len > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "header line too long",
                ));
            }
            buf.extend_from_slice(available);
            reader.consume(len);
        }
    }
    let count = buf.len();
    let s = String::from_utf8(buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-utf8 header"))?;
    out.push_str(&s);
    Ok(count)
}

struct ChunkedBodyReader<'a> {
    reader: &'a mut BufReader<TcpStream>,
    remaining_in_chunk: usize,
    done: bool,
}

impl<'a> ChunkedBodyReader<'a> {
    fn new(reader: &'a mut BufReader<TcpStream>) -> Self {
        Self {
            reader,
            remaining_in_chunk: 0,
            done: false,
        }
    }

    fn read_next_chunk_header(&mut self) -> io::Result<usize> {
        let mut line = String::new();
        let n = read_bounded_line(self.reader, &mut line, 1024)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete upload stream: unexpected EOF reading chunk size",
            ));
        }
        let hex_part = line
            .trim_end_matches(['\r', '\n'])
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        usize::from_str_radix(hex_part, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"))
    }

    fn consume_crlf(&mut self) -> io::Result<()> {
        let mut crlf = [0u8; 2];
        self.reader.read_exact(&mut crlf)?;
        if &crlf != b"\r\n" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid chunk terminator",
            ));
        }
        Ok(())
    }
}

impl Read for ChunkedBodyReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        while self.remaining_in_chunk == 0 {
            let size = self.read_next_chunk_header()?;
            if size == 0 {
                // Consume optional trailer lines ending with an empty line.
                loop {
                    let mut trailer = String::new();
                    let n = read_bounded_line(self.reader, &mut trailer, 4096)?;
                    if n == 0 || trailer.trim_end_matches(['\r', '\n']).is_empty() {
                        break;
                    }
                }
                self.done = true;
                return Ok(0);
            }
            self.remaining_in_chunk = size;
        }
        let to_read = buf.len().min(self.remaining_in_chunk);
        let n = self.reader.read(&mut buf[..to_read])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete upload stream: unexpected EOF mid-chunk",
            ));
        }
        self.remaining_in_chunk -= n;
        if self.remaining_in_chunk == 0 {
            self.consume_crlf()?;
        }
        Ok(n)
    }
}

fn write_json_response(
    writer: &mut TcpStream,
    status: u16,
    body: &serde_json::Value,
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Error",
    };
    let payload = body.to_string();
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    writer.write_all(header.as_bytes())?;
    writer.write_all(payload.as_bytes())?;
    writer.flush()
}

fn verify_bearer_auth(headers: &HashMap<String, String>, expected_token: &str) -> bool {
    let Some(auth) = headers.get("authorization") else {
        return false;
    };
    let Some((scheme, token)) = auth.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    constant_time_eq(token.trim().as_bytes(), expected_token.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn normalize_dir(dir: &str) -> String {
    let trimmed = dir.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn is_dir_allowed(dir: &str, allowed_prefixes: &[String]) -> bool {
    let norm = normalize_dir(dir);
    allowed_prefixes.iter().any(|prefix| {
        let p = normalize_dir(prefix);
        if p == "/" {
            true
        } else {
            norm == p || norm.starts_with(&format!("{p}/"))
        }
    })
}

fn classify_ftp_error(err: &str, during_dir_op: bool) -> &'static str {
    if err.contains(" 530 ") || err.contains("-> 530") || err.contains("Login") {
        "ftp_auth_failed"
    } else if during_dir_op && (err.contains("CWD ") || err.contains(" 550 ") || err.contains("MKD ")) {
        "ftp_directory_unavailable"
    } else {
        "ftp_unavailable"
    }
}

fn percent_decode(input: &str) -> Result<String, ()> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(());
            }
            let hi = hex_val(bytes[i + 1]).ok_or(())?;
            let lo = hex_val(bytes[i + 2]).ok_or(())?;
            out.push((hi << 4) | lo);
            i += 3;
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
