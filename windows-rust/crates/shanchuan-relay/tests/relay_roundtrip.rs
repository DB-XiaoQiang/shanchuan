use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use shanchuan_core::i18n::Language;
use shanchuan_core::models::{
    validate_relay_endpoint, AppSettings, HistoryEntry, HistoryKind, NetworkMode, TransportMode,
};
use shanchuan_core::preparation::prepare_transfer;
use shanchuan_core::receive::FtpReceiveService;
use shanchuan_core::stores::ReceiveStateStore;
use shanchuan_core::transfer::{FtpTransferService, TransferRoute};
use shanchuan_relay::{spawn_relay_server, RelayServerConfig};
use tempfile::tempdir;

#[derive(Default)]
struct FtpState {
    dirs: HashSet<String>,
    files: HashMap<String, Vec<u8>>,
    expected_user: String,
    expected_pass: String,
}

struct MockFtpServer {
    port: u16,
    state: Arc<Mutex<FtpState>>,
}

impl MockFtpServer {
    fn start(initial_dirs: &[&str], user: &str, pass: &str) -> Self {
        let mut st = FtpState {
            expected_user: user.to_string(),
            expected_pass: pass.to_string(),
            ..Default::default()
        };
        st.dirs.insert("/".to_string());
        for d in initial_dirs {
            st.dirs.insert((*d).to_string());
        }
        let state = Arc::new(Mutex::new(st));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state_bg = Arc::clone(&state);

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let st = Arc::clone(&state_bg);
                thread::spawn(move || handle_ftp_client(stream, st));
            }
        });

        Self { port, state }
    }
}

fn normalize_path(cwd: &str, arg: &str) -> String {
    let raw = if arg.starts_with('/') {
        arg.to_string()
    } else if cwd == "/" {
        format!("/{arg}")
    } else {
        format!("{cwd}/{arg}")
    };
    let parts: Vec<&str> = raw.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

fn handle_ftp_client(stream: TcpStream, state: Arc<Mutex<FtpState>>) {
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let _ = writer.write_all(b"220 Mock FTP Ready\r\n");

    let mut cwd = "/".to_string();
    let mut pending_user = String::new();
    let mut authed = false;
    let mut pasv_listener: Option<TcpListener> = None;

    let mut line = String::new();
    loop {
        line.clear();
        let Ok(n) = reader.read_line(&mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let (cmd, arg) = match trimmed.split_once(' ') {
            Some((c, a)) => (c.to_ascii_uppercase(), a.trim()),
            None => (trimmed.to_ascii_uppercase(), ""),
        };

        match cmd.as_str() {
            "USER" => {
                pending_user = arg.to_string();
                let _ = writer.write_all(b"331 Password required\r\n");
            }
            "PASS" => {
                let st = state.lock().unwrap();
                if pending_user == st.expected_user && arg == st.expected_pass {
                    authed = true;
                    let _ = writer.write_all(b"230 Logged in\r\n");
                } else {
                    let _ = writer.write_all(b"530 Login incorrect\r\n");
                }
            }
            "TYPE" => {
                let _ = writer.write_all(b"200 Type set\r\n");
            }
            "CWD" if authed => {
                let target = normalize_path(&cwd, arg);
                let exists = state.lock().unwrap().dirs.contains(&target);
                if exists {
                    cwd = target;
                    let _ = writer.write_all(b"250 OK\r\n");
                } else {
                    let _ = writer.write_all(b"550 No such directory\r\n");
                }
            }
            "MKD" if authed => {
                let target = normalize_path(&cwd, arg);
                state.lock().unwrap().dirs.insert(target);
                let _ = writer.write_all(b"257 Directory created\r\n");
            }
            "PASV" if authed => {
                let dl = TcpListener::bind("127.0.0.1:0").unwrap();
                let p = dl.local_addr().unwrap().port();
                pasv_listener = Some(dl);
                let resp = format!("227 Entering Passive Mode (127,0,0,1,{},{})\r\n", p / 256, p % 256);
                let _ = writer.write_all(resp.as_bytes());
            }
            "STOR" if authed => {
                let target = normalize_path(&cwd, arg);
                if let Some(dl) = pasv_listener.take() {
                    let _ = writer.write_all(b"150 Opening data connection\r\n");
                    if let Ok((mut ds, _)) = dl.accept() {
                        let mut buf = Vec::new();
                        let _ = ds.read_to_end(&mut buf);
                        state.lock().unwrap().files.insert(target, buf);
                        let _ = writer.write_all(b"226 Transfer complete\r\n");
                    } else {
                        let _ = writer.write_all(b"425 Data failed\r\n");
                    }
                } else {
                    let _ = writer.write_all(b"425 Use PASV first\r\n");
                }
            }
            "NLST" if authed => {
                let target = normalize_path(&cwd, arg);
                if let Some(dl) = pasv_listener.take() {
                    let prefix = if target == "/" {
                        "/".to_string()
                    } else {
                        format!("{target}/")
                    };
                    let names: Vec<String> = state
                        .lock()
                        .unwrap()
                        .files
                        .keys()
                        .filter_map(|k| k.strip_prefix(&prefix))
                        .filter(|rest| !rest.contains('/'))
                        .map(|s| s.to_string())
                        .collect();
                    let _ = writer.write_all(b"150 Listing\r\n");
                    if let Ok((mut ds, _)) = dl.accept() {
                        for name in names {
                            let _ = ds.write_all(format!("{name}\r\n").as_bytes());
                        }
                        let _ = writer.write_all(b"226 Listing complete\r\n");
                    }
                } else {
                    let _ = writer.write_all(b"425 Use PASV first\r\n");
                }
            }
            "SIZE" if authed => {
                let target = normalize_path(&cwd, arg);
                if let Some(data) = state.lock().unwrap().files.get(&target) {
                    let _ = writer.write_all(format!("213 {}\r\n", data.len()).as_bytes());
                } else {
                    let _ = writer.write_all(b"550 Not found\r\n");
                }
            }
            "RETR" if authed => {
                let target = normalize_path(&cwd, arg);
                if let Some(dl) = pasv_listener.take() {
                    let maybe = state.lock().unwrap().files.get(&target).cloned();
                    if let Some(data) = maybe {
                        let _ = writer.write_all(b"150 Opening data connection\r\n");
                        if let Ok((mut ds, _)) = dl.accept() {
                            let _ = ds.write_all(&data);
                            let _ = writer.write_all(b"226 Transfer complete\r\n");
                        }
                    } else {
                        let _ = writer.write_all(b"550 Not found\r\n");
                    }
                } else {
                    let _ = writer.write_all(b"425 Use PASV first\r\n");
                }
            }
            "DELE" if authed => {
                let target = normalize_path(&cwd, arg);
                if state.lock().unwrap().files.remove(&target).is_some() {
                    let _ = writer.write_all(b"250 Deleted\r\n");
                } else {
                    let _ = writer.write_all(b"550 Not found\r\n");
                }
            }
            "QUIT" => {
                let _ = writer.write_all(b"221 Bye\r\n");
                break;
            }
            _ => {
                let _ = writer.write_all(b"502 Not implemented\r\n");
            }
        }
    }
}

fn closed_local_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

#[test]
fn relay_mode_streams_text_and_folder_to_ftp_and_intranet_receives() {
    let ftp = MockFtpServer::start(&["/share", "/jiemi"], "lanuser", "lansecret");
    let relay_token = "super-secret-relay-token-2026";
    let relay = spawn_relay_server(RelayServerConfig {
        bind_addr: "127.0.0.1:0".to_string(),
        allow_any_bind: false,
        auth_token: relay_token.to_string(),
        ftp_host: "127.0.0.1".to_string(),
        ftp_port: ftp.port,
        ftp_username: "lanuser".to_string(),
        ftp_password: "lansecret".to_string(),
        default_dir: "/share".to_string(),
        allowed_dir_prefixes: vec!["/share".to_string(), "/jiemi".to_string()],
        max_concurrent_uploads: 8,
        ftp_connect_timeout: Duration::from_secs(5),
        ftp_io_timeout: Duration::from_secs(15),
    })
    .unwrap();

    let work = tempdir().unwrap();
    let receive_dir = work.path().join("intranet-received");
    let state_dir = work.path().join("intranet-state");
    let cancel = AtomicBool::new(false);

    // Home client configured ONLY with relay endpoint & token (no LAN FTP host or FTP password!)
    let home_settings = AppSettings {
        directory: "/share".to_string(),
        network_mode: NetworkMode::External,
        transport_mode: TransportMode::Relay,
        relay_endpoint: format!("http://{}", relay.addr),
        directory_exclusion_rules: "node_modules/\n*.tmp\n".to_string(),
        ..Default::default()
    };

    // 1. Read-only health check through relay verifies LAN FTP login + CWD without uploading
    let route = FtpTransferService::test_connection_with_relay(
        &home_settings,
        "",
        relay_token,
        Language::ZhHans,
    )
    .unwrap();
    assert_eq!(route, TransferRoute::Relay);
    assert!(ftp.state.lock().unwrap().files.is_empty());

    // 2. Upload folder via relay -> verify progress callback & intranet receive roundtrip
    let project = work.path().join("home-vue-app");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::create_dir_all(project.join("node_modules/pkg")).unwrap();
    fs::write(project.join("src/index.vue"), "<template>from home via 109->56</template>").unwrap();
    fs::write(project.join("src/big.bin"), vec![0x5Au8; 192 * 1024]).unwrap();
    fs::write(project.join("node_modules/pkg/skip.js"), "ignored").unwrap();
    fs::write(project.join("draft.tmp"), "ignored").unwrap();

    let folder_entry = HistoryEntry::new_files(vec![project.to_string_lossy().to_string()]);
    let prepared = prepare_transfer(
        &folder_entry,
        &home_settings,
        1_700_100_000_001,
        &cancel,
        Language::ZhHans,
        |_| {},
    )
    .unwrap();
    assert_eq!(prepared.excluded_item_count, 2);

    let mut observed_routes = Vec::new();
    let mut progress_points = Vec::new();
    let used_route = FtpTransferService::upload_prepared_with_relay(
        &prepared,
        &home_settings,
        "",
        relay_token,
        &cancel,
        Language::ZhHans,
        |r| observed_routes.push(r),
        |_, vals| progress_points.push(vals.fraction),
    )
    .unwrap();
    assert_eq!(used_route, TransferRoute::Relay);
    assert_eq!(observed_routes, vec![TransferRoute::Relay]);
    assert!(progress_points.last().copied().unwrap_or(0.0) >= 0.99);

    // 3. Intranet Windows receiver connects directly to 10.10.18.5 (MockFtpServer) with ZERO changes!
    let intranet_settings = AppSettings {
        host: "127.0.0.1".to_string(),
        port: ftp.port,
        username: "lanuser".to_string(),
        directory: "/share".to_string(),
        network_mode: NetworkMode::Internal,
        receive_directory: receive_dir.to_string_lossy().to_string(),
        ..Default::default()
    };
    let receiver = FtpReceiveService::new(ReceiveStateStore::new(&state_dir));
    let batch = receiver
        .receive_pending(&intranet_settings, "lansecret", &cancel, Language::ZhHans)
        .unwrap();
    assert!(batch.failures.is_empty());
    assert_eq!(batch.received.len(), 1);
    assert_eq!(batch.received[0].kind, HistoryKind::File);
    let received_project = std::path::PathBuf::from(&batch.received[0].paths[0]);
    assert_eq!(
        fs::read_to_string(received_project.join("src/index.vue")).unwrap(),
        "<template>from home via 109->56</template>"
    );
    assert_eq!(
        fs::read(received_project.join("src/big.bin")).unwrap().len(),
        192 * 1024
    );
    assert!(!received_project.join("node_modules").exists());
    assert!(!received_project.join("draft.tmp").exists());
    assert!(ftp.state.lock().unwrap().files.is_empty());

    relay.stop();
}

#[test]
fn auto_mode_prefers_direct_when_reachable_and_falls_back_to_relay_when_unreachable() {
    let ftp = MockFtpServer::start(&["/share"], "lanuser", "lansecret");
    let relay_token = "auto-fallback-token-999";
    let relay = spawn_relay_server(RelayServerConfig {
        bind_addr: "127.0.0.1:0".to_string(),
        allow_any_bind: false,
        auth_token: relay_token.to_string(),
        ftp_host: "127.0.0.1".to_string(),
        ftp_port: ftp.port,
        ftp_username: "lanuser".to_string(),
        ftp_password: "lansecret".to_string(),
        default_dir: "/share".to_string(),
        allowed_dir_prefixes: vec!["/share".to_string()],
        max_concurrent_uploads: 4,
        ftp_connect_timeout: Duration::from_secs(5),
        ftp_io_timeout: Duration::from_secs(10),
    })
    .unwrap();

    let cancel = AtomicBool::new(false);

    // Case A: Office LAN — direct FTP is reachable -> Auto picks Direct
    let office_settings = AppSettings {
        host: "127.0.0.1".to_string(),
        port: ftp.port,
        username: "lanuser".to_string(),
        directory: "/share".to_string(),
        network_mode: NetworkMode::External,
        transport_mode: TransportMode::Auto,
        relay_endpoint: format!("http://{}", relay.addr),
        ..Default::default()
    };
    let office_route = FtpTransferService::test_connection_with_relay(
        &office_settings,
        "lansecret",
        relay_token,
        Language::ZhHans,
    )
    .unwrap();
    assert_eq!(office_route, TransferRoute::Direct);

    // Case B: Home — direct FTP port is unreachable -> Auto falls back to Relay seamlessly
    let home_settings = AppSettings {
        port: closed_local_port(),
        ..office_settings.clone()
    };
    let home_test_route = FtpTransferService::test_connection_with_relay(
        &home_settings,
        "lansecret",
        relay_token,
        Language::ZhHans,
    )
    .unwrap();
    assert_eq!(home_test_route, TransferRoute::Relay);

    let text_entry = HistoryEntry::new_text("hello from auto fallback".to_string());
    let prepared = prepare_transfer(
        &text_entry,
        &home_settings,
        1_700_200_000_001,
        &cancel,
        Language::ZhHans,
        |_| {},
    )
    .unwrap();
    let upload_route = FtpTransferService::upload_prepared_with_relay(
        &prepared,
        &home_settings,
        "lansecret",
        relay_token,
        &cancel,
        Language::ZhHans,
        |_| {},
        |_, _| {},
    )
    .unwrap();
    assert_eq!(upload_route, TransferRoute::Relay);
    assert_eq!(
        ftp.state
            .lock()
            .unwrap()
            .files
            .get("/share/system_temp/copy.temp.1700200000001")
            .cloned(),
        Some(b"hello from auto fallback".to_vec())
    );

    relay.stop();
}

#[test]
fn relay_enforces_auth_allowlist_https_policy_expect_continue_and_chunked() {
    // 1. Non-loopback HTTP endpoint must be rejected
    assert!(validate_relay_endpoint("http://100.124.157.109:8443", Language::ZhHans).is_some());
    assert!(validate_relay_endpoint("http://relay.example.com", Language::ZhHans).is_some());
    assert!(validate_relay_endpoint("https://relay.example.com:8443", Language::ZhHans).is_none());
    assert!(validate_relay_endpoint("http://127.0.0.1:18443", Language::ZhHans).is_none());

    // 2. Wildcard 0.0.0.0 bind rejected unless explicitly opted in
    let wildcard_cfg = RelayServerConfig {
        bind_addr: "0.0.0.0:18443".to_string(),
        allow_any_bind: false,
        auth_token: "token123456789012".to_string(),
        ftp_host: "127.0.0.1".to_string(),
        ftp_port: 21,
        ftp_username: "u".to_string(),
        ftp_password: "p".to_string(),
        default_dir: "/share".to_string(),
        allowed_dir_prefixes: vec!["/share".to_string()],
        max_concurrent_uploads: 4,
        ftp_connect_timeout: Duration::from_secs(5),
        ftp_io_timeout: Duration::from_secs(5),
    };
    assert!(wildcard_cfg.validate().is_err());

    let ftp = MockFtpServer::start(&["/share", "/secret"], "u", "p");
    let token = "valid-token-abcdef";
    let relay = spawn_relay_server(RelayServerConfig {
        bind_addr: "127.0.0.1:0".to_string(),
        allow_any_bind: false,
        auth_token: token.to_string(),
        ftp_host: "127.0.0.1".to_string(),
        ftp_port: ftp.port,
        ftp_username: "u".to_string(),
        ftp_password: "p".to_string(),
        default_dir: "/share".to_string(),
        allowed_dir_prefixes: vec!["/share".to_string()],
        max_concurrent_uploads: 4,
        ftp_connect_timeout: Duration::from_secs(5),
        ftp_io_timeout: Duration::from_secs(10),
    })
    .unwrap();

    // 3. Wrong token -> 401 and token never echoed
    let bad_settings = AppSettings {
        directory: "/share".to_string(),
        network_mode: NetworkMode::External,
        transport_mode: TransportMode::Relay,
        relay_endpoint: format!("http://{}", relay.addr),
        ..Default::default()
    };
    let err = FtpTransferService::test_connection_with_relay(
        &bad_settings,
        "",
        "wrong-token-xyz",
        Language::ZhHans,
    )
    .unwrap_err();
    assert!(err.contains("401"));
    assert!(!err.contains("wrong-token-xyz"));

    // 4. Forbidden directory (/secret not in allowlist) -> 403
    let forbidden_settings = AppSettings {
        directory: "/secret".to_string(),
        ..bad_settings.clone()
    };
    let err = FtpTransferService::test_connection_with_relay(
        &forbidden_settings,
        "",
        token,
        Language::ZhHans,
    )
    .unwrap_err();
    assert!(err.contains("403"));

    // 5. Raw HTTP/1.1 Expect: 100-continue succeeds when authorized
    {
        let mut s = TcpStream::connect(relay.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let req = format!(
            "PUT /v1/upload?dir=%2Fshare%2Fsystem_temp&name=expect_test HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Authorization: Bearer {token}\r\n\
             Expect: 100-continue\r\n\
             Content-Length: 11\r\n\r\n"
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut reader = BufReader::new(s.try_clone().unwrap());
        let mut status_line = String::new();
        reader.read_line(&mut status_line).unwrap();
        assert!(status_line.starts_with("HTTP/1.1 100 Continue"));
        let mut empty = String::new();
        reader.read_line(&mut empty).unwrap();

        s.write_all(b"hello world").unwrap();
        let mut final_resp = String::new();
        reader.read_to_string(&mut final_resp).unwrap();
        assert!(final_resp.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(
            ftp.state.lock().unwrap().files.get("/share/system_temp/expect_test"),
            Some(&b"hello world".to_vec())
        );
    }

    // 6. Raw HTTP/1.1 Transfer-Encoding: chunked streams cleanly
    {
        let mut s = TcpStream::connect(relay.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let req = format!(
            "PUT /v1/upload?dir=%2Fshare%2Fsystem_temp&name=chunked_test HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Authorization: Bearer {token}\r\n\
             Transfer-Encoding: chunked\r\n\r\n\
             5\r\nhello\r\n\
             6\r\n chunk\r\n\
             0\r\n\r\n"
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(
            ftp.state.lock().unwrap().files.get("/share/system_temp/chunked_test"),
            Some(&b"hello chunk".to_vec())
        );
    }

    // 7. Premature EOF before Content-Length returns 400 (never 200)
    {
        let mut s = TcpStream::connect(relay.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let req = format!(
            "PUT /v1/upload?dir=%2Fshare%2Fsystem_temp&name=truncated_test HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Authorization: Bearer {token}\r\n\
             Content-Length: 500\r\n\r\n\
             short"
        );
        s.write_all(req.as_bytes()).unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request"), "unexpected resp: {resp}");
    }

    relay.stop();
}
