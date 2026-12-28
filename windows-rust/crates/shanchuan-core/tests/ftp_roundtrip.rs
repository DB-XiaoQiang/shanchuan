use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use shanchuan_core::ftp_client::FtpSessionPool;
use shanchuan_core::i18n::Language;
use shanchuan_core::models::{
    AppSettings, HistoryEntry, HistoryKind, NetworkMode, ReceiveConflictPolicy,
};
use shanchuan_core::preparation::prepare_transfer;
use shanchuan_core::receive::{FtpReceiveService, ReceiveProgressEvent};
use shanchuan_core::stores::ReceiveStateStore;
use shanchuan_core::transfer::FtpTransferService;
use tempfile::tempdir;

#[derive(Default)]
struct MockFtpState {
    dirs: Vec<String>,
    files: HashMap<String, Vec<u8>>,
    deleted: Vec<String>,
    support_size: bool,
    accept_count: usize,
    fail_next_pasv_count: usize,
    drop_after_nlst: bool,
}

struct MockFtpServer {
    port: u16,
    state: Arc<Mutex<MockFtpState>>,
    stop: Arc<AtomicBool>,
}

impl MockFtpServer {
    fn start(initial_dirs: &[&str]) -> Self {
        Self::start_with_options(initial_dirs, true)
    }

    fn start_with_options(initial_dirs: &[&str], support_size: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut init = MockFtpState {
            support_size,
            ..Default::default()
        };
        init.dirs.push("/".to_string());
        for d in initial_dirs {
            init.dirs.push(normalize_path(d));
        }
        let state = Arc::new(Mutex::new(init));
        let stop = Arc::new(AtomicBool::new(false));

        let state_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);
        thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        state_bg.lock().unwrap().accept_count += 1;
                        let st = Arc::clone(&state_bg);
                        thread::spawn(move || handle_client(stream, st));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self { port, state, stop }
    }
}

impl Drop for MockFtpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn normalize_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

fn join_remote(cwd: &str, arg: &str) -> String {
    if arg.starts_with('/') {
        normalize_path(arg)
    } else if cwd == "/" {
        format!("/{arg}")
    } else {
        format!("{cwd}/{arg}")
    }
}

fn handle_client(stream: TcpStream, state: Arc<Mutex<MockFtpState>>) {
    let _ = stream.set_nonblocking(false);
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;
    let _ = writer.write_all(b"220 Mock FTP ready\r\n");

    let mut cwd = "/".to_string();
    let mut pasv_listener: Option<TcpListener> = None;

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let (cmd, arg) = match trimmed.find(' ') {
            Some(pos) => (trimmed[..pos].to_ascii_uppercase(), trimmed[pos + 1..].trim()),
            None => (trimmed.to_ascii_uppercase(), ""),
        };

        match cmd.as_str() {
            "USER" => {
                let _ = writer.write_all(b"331 Password required\r\n");
            }
            "PASS" => {
                if arg == "secret" {
                    let _ = writer.write_all(b"230 Logged in\r\n");
                } else {
                    let _ = writer.write_all(b"530 Login incorrect\r\n");
                }
            }
            "OPTS" | "TYPE" => {
                let _ = writer.write_all(b"200 OK\r\n");
            }
            "CWD" => {
                let target = join_remote(&cwd, arg);
                let exists = state.lock().unwrap().dirs.contains(&target);
                if exists {
                    cwd = target;
                    let _ = writer.write_all(b"250 Directory changed\r\n");
                } else {
                    let _ = writer.write_all(b"550 No such directory\r\n");
                }
            }
            "MKD" => {
                let target = join_remote(&cwd, arg);
                let mut guard = state.lock().unwrap();
                if !guard.dirs.contains(&target) {
                    guard.dirs.push(target);
                }
                let _ = writer.write_all(b"257 Directory created\r\n");
            }
            "PASV" => {
                let fail_this_pasv = {
                    let mut guard = state.lock().unwrap();
                    if guard.fail_next_pasv_count > 0 {
                        guard.fail_next_pasv_count -= 1;
                        true
                    } else {
                        false
                    }
                };
                if fail_this_pasv {
                    // Bind and immediately drop a loopback listener to simulate an unreachable/collided passive port.
                    let dead_port = {
                        let tmp = TcpListener::bind("127.0.0.1:0").unwrap();
                        tmp.local_addr().unwrap().port()
                    };
                    let p1 = dead_port / 256;
                    let p2 = dead_port % 256;
                    pasv_listener = None;
                    let resp = format!("227 Entering Passive Mode (127,0,0,1,{p1},{p2}).\r\n");
                    let _ = writer.write_all(resp.as_bytes());
                } else {
                    let data_listener = TcpListener::bind("127.0.0.1:0").unwrap();
                    let addr: SocketAddr = data_listener.local_addr().unwrap();
                    let p1 = addr.port() / 256;
                    let p2 = addr.port() % 256;
                    pasv_listener = Some(data_listener);
                    let resp = format!("227 Entering Passive Mode (127,0,0,1,{p1},{p2}).\r\n");
                    let _ = writer.write_all(resp.as_bytes());
                }
            }
            "NLST" => {
                let target_dir = if arg.is_empty() {
                    cwd.clone()
                } else {
                    join_remote(&cwd, arg)
                };
                let prefix = if target_dir == "/" {
                    "/".to_string()
                } else {
                    format!("{target_dir}/")
                };
                let names: Vec<String> = {
                    let guard = state.lock().unwrap();
                    guard
                        .files
                        .keys()
                        .filter_map(|k| {
                            k.strip_prefix(&prefix).and_then(|rest| {
                                if !rest.contains('/') {
                                    Some(rest.to_string())
                                } else {
                                    None
                                }
                            })
                        })
                        .collect()
                };
                if let Some(listener) = pasv_listener.take() {
                    let _ = writer.write_all(b"150 Opening data connection\r\n");
                    if let Ok((mut data, _)) = listener.accept() {
                        for name in names {
                            let _ = data.write_all(format!("{name}\r\n").as_bytes());
                        }
                    }
                    let _ = writer.write_all(b"226 Transfer complete\r\n");
                    if state.lock().unwrap().drop_after_nlst {
                        break;
                    }
                } else {
                    let _ = writer.write_all(b"425 Use PASV first\r\n");
                }
            }
            "STOR" => {
                let target = join_remote(&cwd, arg);
                if let Some(listener) = pasv_listener.take() {
                    let _ = writer.write_all(b"150 Ready to receive\r\n");
                    if let Ok((mut data, _)) = listener.accept() {
                        let mut buf = Vec::new();
                        let _ = data.read_to_end(&mut buf);
                        state.lock().unwrap().files.insert(target, buf);
                    }
                    let _ = writer.write_all(b"226 Transfer complete\r\n");
                } else {
                    let _ = writer.write_all(b"425 Use PASV first\r\n");
                }
            }
            "SIZE" => {
                let target = join_remote(&cwd, arg);
                let guard = state.lock().unwrap();
                if !guard.support_size {
                    let _ = writer.write_all(b"502 SIZE not implemented\r\n");
                } else if let Some(bytes) = guard.files.get(&target) {
                    let resp = format!("213 {}\r\n", bytes.len());
                    let _ = writer.write_all(resp.as_bytes());
                } else {
                    let _ = writer.write_all(b"550 File not found\r\n");
                }
            }
            "RETR" => {
                let target = join_remote(&cwd, arg);
                let data_bytes = state.lock().unwrap().files.get(&target).cloned();
                match (data_bytes, pasv_listener.take()) {
                    (Some(bytes), Some(listener)) => {
                        let _ = writer.write_all(b"150 Sending file\r\n");
                        if let Ok((mut data, _)) = listener.accept() {
                            let _ = data.write_all(&bytes);
                        }
                        let _ = writer.write_all(b"226 Transfer complete\r\n");
                    }
                    _ => {
                        let _ = writer.write_all(b"550 File not found\r\n");
                    }
                }
            }
            "DELE" => {
                let target = join_remote(&cwd, arg);
                let mut guard = state.lock().unwrap();
                if guard.files.remove(&target).is_some() {
                    guard.deleted.push(target);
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

fn base_settings(port: u16, mode: NetworkMode, receive_dir: &std::path::Path) -> AppSettings {
    AppSettings {
        host: "127.0.0.1".to_string(),
        port,
        username: "tester".to_string(),
        directory: "/share".to_string(),
        network_mode: mode,
        receive_directory: receive_dir.to_string_lossy().to_string(),
        directory_exclusion_rules: "projects/\n*.tmp\n".to_string(),
        ..Default::default()
    }
}

#[test]
fn end_to_end_text_folder_md5_and_policy_enforcement() {
    let server = MockFtpServer::start(&["/share"]);
    let work = tempdir().unwrap();
    let receive_dir = work.path().join("received");
    let state_dir = work.path().join("state");

    let ext_settings = base_settings(server.port, NetworkMode::External, &receive_dir);
    let int_settings = base_settings(server.port, NetworkMode::Internal, &receive_dir);
    let cancel = AtomicBool::new(false);

    // 1. Read-only connection test
    FtpTransferService::test_connection(&ext_settings, "secret", Language::ZhHans).unwrap();
    assert!(server.state.lock().unwrap().files.is_empty());

    // 2. Network mode enforcement
    let text_entry = HistoryEntry::new_text("你好，闪传 Rust 版！".to_string());
    let prepared_text = prepare_transfer(
        &text_entry,
        &ext_settings,
        1_700_000_000_001,
        &cancel,
        Language::ZhHans,
        |_| {},
    )
    .unwrap();
    assert!(
        FtpTransferService::upload_prepared(
            &prepared_text,
            &int_settings,
            "secret",
            &cancel,
            Language::ZhHans,
            |_, _| {}
        )
        .is_err()
    );

    // 3. Upload text on External -> Receive on Internal
    FtpTransferService::upload_prepared(
        &prepared_text,
        &ext_settings,
        "secret",
        &cancel,
        Language::ZhHans,
        |_, _| {},
    )
    .unwrap();

    let receiver = FtpReceiveService::new(ReceiveStateStore::new(&state_dir));
    assert!(receiver
        .receive_pending(&ext_settings, "secret", &cancel, Language::ZhHans)
        .is_err());

    let batch1 = receiver
        .receive_pending(&int_settings, "secret", &cancel, Language::ZhHans)
        .unwrap();
    assert_eq!(batch1.received.len(), 1);
    assert_eq!(batch1.received[0].kind, HistoryKind::Text);
    assert_eq!(batch1.received[0].content, "你好，闪传 Rust 版！");
    assert!(server.state.lock().unwrap().files.is_empty());

    // 4. Upload folder with exclusions -> Receive & safely extract -> Default BatchSubdir keeps original name
    let project = work.path().join("spgd-demo");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::create_dir_all(project.join("projects/cache")).unwrap();
    fs::write(project.join("src/App.java"), "class App {}").unwrap();
    fs::write(project.join("note.tmp"), "ignored").unwrap();
    fs::write(project.join("projects/cache/blob.bin"), vec![7u8; 2048]).unwrap();

    let folder_entry = HistoryEntry::new_files(vec![project.to_string_lossy().to_string()]);
    let mut batch_paths = Vec::new();
    for ts in [1_700_000_000_002i64, 1_700_000_000_003i64] {
        let prepared = prepare_transfer(
            &folder_entry,
            &ext_settings,
            ts,
            &cancel,
            Language::ZhHans,
            |_| {},
        )
        .unwrap();
        assert_eq!(prepared.excluded_item_count, 2);
        FtpTransferService::upload_prepared(
            &prepared,
            &ext_settings,
            "secret",
            &cancel,
            Language::ZhHans,
            |_, _| {},
        )
        .unwrap();
        let batch = receiver
            .receive_pending(&int_settings, "secret", &cancel, Language::ZhHans)
            .unwrap();
        assert_eq!(batch.received.len(), 1);
        assert!(batch.failures.is_empty());
        batch_paths.push(std::path::PathBuf::from(&batch.received[0].paths[0]));
    }

    assert_ne!(batch_paths[0], batch_paths[1]);
    for received_folder in &batch_paths {
        assert_eq!(
            received_folder.file_name().and_then(|s| s.to_str()),
            Some("spgd-demo")
        );
        assert_eq!(
            fs::read_to_string(received_folder.join("src/App.java")).unwrap(),
            "class App {}"
        );
        assert!(!received_folder.join("projects").exists());
        assert!(!received_folder.join("note.tmp").exists());
    }

    // 5. Corrupt remote payload -> MD5 mismatch must retain remote files
    let file_path = work.path().join("hello.txt");
    fs::write(&file_path, "integrity check").unwrap();
    let file_entry = HistoryEntry::new_files(vec![file_path.to_string_lossy().to_string()]);
    let prepared_file = prepare_transfer(
        &file_entry,
        &ext_settings,
        1_700_000_000_004,
        &cancel,
        Language::ZhHans,
        |_| {},
    )
    .unwrap();
    FtpTransferService::upload_prepared(
        &prepared_file,
        &ext_settings,
        "secret",
        &cancel,
        Language::ZhHans,
        |_, _| {},
    )
    .unwrap();
    // Corrupt the uploaded entity on server
    server
        .state
        .lock()
        .unwrap()
        .files
        .insert("/share/system_temp/hello".to_string(), b"CORRUPTED".to_vec());

    let batch_corrupt = receiver
        .receive_pending(&int_settings, "secret", &cancel, Language::ZhHans)
        .unwrap();
    assert!(batch_corrupt.received.is_empty());
    assert_eq!(batch_corrupt.failures.len(), 1);
    assert!(server
        .state
        .lock()
        .unwrap()
        .files
        .contains_key("/share/system_temp/hello"));
    assert!(server
        .state
        .lock()
        .unwrap()
        .files
        .contains_key("/share/system_temp/copy.temp.1700000000004"));
}

#[test]
fn receive_conflict_policies_batch_overwrite_and_rename() {
    let server = MockFtpServer::start(&["/share"]);
    let work = tempdir().unwrap();
    let ext_settings = base_settings(server.port, NetworkMode::External, &work.path().join("ext"));
    let cancel = AtomicBool::new(false);

    // Helper to upload a single file `index.vue` with given content & timestamp
    let upload_vue = |content: &str, ts: i64| {
        let src = work.path().join("index.vue");
        fs::write(&src, content).unwrap();
        let entry = HistoryEntry::new_files(vec![src.to_string_lossy().to_string()]);
        let prepared =
            prepare_transfer(&entry, &ext_settings, ts, &cancel, Language::ZhHans, |_| {}).unwrap();
        FtpTransferService::upload_prepared(
            &prepared,
            &ext_settings,
            "secret",
            &cancel,
            Language::ZhHans,
            |_, _| {},
        )
        .unwrap();
    };

    // 1. Default BatchSubdir: both batches keep exact filename `index.vue` and preserve both versions
    let dir_batch = work.path().join("recv-batch");
    let mut settings_batch = base_settings(server.port, NetworkMode::Internal, &dir_batch);
    assert_eq!(
        settings_batch.receive_conflict_policy,
        ReceiveConflictPolicy::BatchSubdir
    );
    let receiver_batch = FtpReceiveService::new(ReceiveStateStore::new(&work.path().join("st-batch")));

    upload_vue("<template>v1</template>", 1_700_000_010_000);
    let r1 = receiver_batch
        .receive_pending(&settings_batch, "secret", &cancel, Language::ZhHans)
        .unwrap();
    upload_vue("<template>v2</template>", 1_700_000_010_001);
    let r2 = receiver_batch
        .receive_pending(&settings_batch, "secret", &cancel, Language::ZhHans)
        .unwrap();

    let p1 = std::path::PathBuf::from(&r1.received[0].paths[0]);
    let p2 = std::path::PathBuf::from(&r2.received[0].paths[0]);
    assert_ne!(p1, p2);
    assert_eq!(p1.file_name().and_then(|s| s.to_str()), Some("index.vue"));
    assert_eq!(p2.file_name().and_then(|s| s.to_str()), Some("index.vue"));
    assert_eq!(fs::read_to_string(&p1).unwrap(), "<template>v1</template>");
    assert_eq!(fs::read_to_string(&p2).unwrap(), "<template>v2</template>");

    // 2. Overwrite mode: file and folder are replaced atomically without `(1)` suffix
    let dir_over = work.path().join("recv-over");
    settings_batch.receive_directory = dir_over.to_string_lossy().to_string();
    settings_batch.receive_conflict_policy = ReceiveConflictPolicy::Overwrite;
    let receiver_over = FtpReceiveService::new(ReceiveStateStore::new(&work.path().join("st-over")));

    upload_vue("v1", 1_700_000_020_000);
    let o1 = receiver_over
        .receive_pending(&settings_batch, "secret", &cancel, Language::ZhHans)
        .unwrap();
    upload_vue("v2-updated", 1_700_000_020_001);
    let o2 = receiver_over
        .receive_pending(&settings_batch, "secret", &cancel, Language::ZhHans)
        .unwrap();

    assert_eq!(o1.received[0].paths[0], o2.received[0].paths[0]);
    assert_eq!(
        fs::read_to_string(dir_over.join("index.vue")).unwrap(),
        "v2-updated"
    );
    assert!(!dir_over.join("index (1).vue").exists());

    // Folder overwrite: old extra file is gone and no backup remnants stay behind
    let proj = work.path().join("demo-proj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("old.txt"), "old").unwrap();
    let entry_proj = HistoryEntry::new_files(vec![proj.to_string_lossy().to_string()]);
    let p_v1 = prepare_transfer(
        &entry_proj,
        &ext_settings,
        1_700_000_020_002,
        &cancel,
        Language::ZhHans,
        |_| {},
    )
    .unwrap();
    FtpTransferService::upload_prepared(&p_v1, &ext_settings, "secret", &cancel, Language::ZhHans, |_, _| {}).unwrap();
    receiver_over
        .receive_pending(&settings_batch, "secret", &cancel, Language::ZhHans)
        .unwrap();
    assert!(dir_over.join("demo-proj/old.txt").exists());

    fs::remove_file(proj.join("old.txt")).unwrap();
    fs::write(proj.join("new.txt"), "new").unwrap();
    let p_v2 = prepare_transfer(
        &entry_proj,
        &ext_settings,
        1_700_000_020_003,
        &cancel,
        Language::ZhHans,
        |_| {},
    )
    .unwrap();
    FtpTransferService::upload_prepared(&p_v2, &ext_settings, "secret", &cancel, Language::ZhHans, |_, _| {}).unwrap();
    let o_dir = receiver_over
        .receive_pending(&settings_batch, "secret", &cancel, Language::ZhHans)
        .unwrap();
    assert!(o_dir.failures.is_empty());
    assert!(o_dir.warnings.is_empty());
    assert!(!dir_over.join("demo-proj/old.txt").exists());
    assert_eq!(fs::read_to_string(dir_over.join("demo-proj/new.txt")).unwrap(), "new");
    assert!(!dir_over.join("demo-proj (1)").exists());
    for entry in fs::read_dir(&dir_over).unwrap().flatten() {
        assert!(!entry.file_name().to_string_lossy().starts_with(".shanchuan-replace-"));
    }

    // 3. Rename mode: legacy `index (1).vue` behavior preserved when explicitly chosen
    let dir_rename = work.path().join("recv-rename");
    let mut settings_rename = base_settings(server.port, NetworkMode::Internal, &dir_rename);
    settings_rename.receive_conflict_policy = ReceiveConflictPolicy::Rename;
    let receiver_rename =
        FtpReceiveService::new(ReceiveStateStore::new(&work.path().join("st-rename")));
    upload_vue("r1", 1_700_000_030_000);
    receiver_rename
        .receive_pending(&settings_rename, "secret", &cancel, Language::ZhHans)
        .unwrap();
    upload_vue("r2", 1_700_000_030_001);
    receiver_rename
        .receive_pending(&settings_rename, "secret", &cancel, Language::ZhHans)
        .unwrap();
    assert_eq!(fs::read_to_string(dir_rename.join("index.vue")).unwrap(), "r1");
    assert_eq!(fs::read_to_string(dir_rename.join("index (1).vue")).unwrap(), "r2");
}

#[test]
fn receive_reports_download_verify_extract_progress_and_skips_plain_text_card() {
    let server = MockFtpServer::start(&["/share"]);
    let work = tempdir().unwrap();
    let receive_dir = work.path().join("received");
    let state_dir = work.path().join("state");
    let ext = base_settings(server.port, NetworkMode::External, &receive_dir);
    let int = base_settings(server.port, NetworkMode::Internal, &receive_dir);
    let cancel = AtomicBool::new(false);

    // 1. Plain text should NOT emit Started/Downloading card events
    let text_entry = HistoryEntry::new_text("short text".to_string());
    let prep_text = prepare_transfer(
        &text_entry,
        &ext,
        1_700_000_040_000,
        &cancel,
        Language::ZhHans,
        |_| {},
    )
    .unwrap();
    FtpTransferService::upload_prepared(&prep_text, &ext, "secret", &cancel, Language::ZhHans, |_, _| {}).unwrap();

    let receiver = FtpReceiveService::new(ReceiveStateStore::new(&state_dir));
    let mut text_events = Vec::new();
    receiver
        .receive_pending_with_progress(&int, "secret", &cancel, Language::ZhHans, |ev| {
            text_events.push(ev);
        })
        .unwrap();
    assert!(text_events
        .iter()
        .all(|ev| matches!(ev, ReceiveProgressEvent::ItemReceived { is_file_transfer: false, .. })));

    // 2. Folder with large payload emits Started -> Downloading -> Verifying -> Extracting -> ItemReceived
    let big_folder = work.path().join("big-project");
    fs::create_dir_all(big_folder.join("src")).unwrap();
    fs::write(big_folder.join("src/a.bin"), vec![0x42u8; 256 * 1024]).unwrap();
    fs::write(big_folder.join("src/b.bin"), vec![0x43u8; 256 * 1024]).unwrap();
    let folder_entry = HistoryEntry::new_files(vec![big_folder.to_string_lossy().to_string()]);
    let prep_folder = prepare_transfer(
        &folder_entry,
        &ext,
        1_700_000_040_001,
        &cancel,
        Language::ZhHans,
        |_| {},
    )
    .unwrap();
    let expected_zip_size = prep_folder.files[0].size;
    FtpTransferService::upload_prepared(&prep_folder, &ext, "secret", &cancel, Language::ZhHans, |_, _| {}).unwrap();

    let mut events = Vec::new();
    let batch = receiver
        .receive_pending_with_progress(&int, "secret", &cancel, Language::ZhHans, |ev| {
            events.push(ev);
        })
        .unwrap();
    assert_eq!(batch.received.len(), 1);
    assert!(events.iter().any(|ev| matches!(
        ev,
        ReceiveProgressEvent::Started {
            total_bytes: Some(sz),
            ..
        } if *sz == expected_zip_size
    )));
    assert!(events.iter().any(|ev| matches!(
        ev,
        ReceiveProgressEvent::Downloading {
            downloaded_bytes,
            total_bytes: Some(sz),
            ..
        } if *sz == expected_zip_size && *downloaded_bytes == expected_zip_size
    )));
    assert!(events
        .iter()
        .any(|ev| matches!(ev, ReceiveProgressEvent::Verifying { .. })));
    assert!(events.iter().any(|ev| matches!(
        ev,
        ReceiveProgressEvent::Extracting {
            extracted_files: 2,
            total_files: 2,
            ..
        }
    )));
    assert!(events.iter().any(|ev| matches!(
        ev,
        ReceiveProgressEvent::ItemReceived {
            is_file_transfer: true,
            ..
        }
    )));

    // 3. Server without SIZE (502) gracefully falls back to indeterminate total_bytes = None
    let server_no_size = MockFtpServer::start_with_options(&["/share"], false);
    let ext2 = base_settings(server_no_size.port, NetworkMode::External, &receive_dir);
    let int2 = base_settings(server_no_size.port, NetworkMode::Internal, &receive_dir);
    let single = work.path().join("payload.bin");
    fs::write(&single, vec![9u8; 128 * 1024]).unwrap();
    let single_entry = HistoryEntry::new_files(vec![single.to_string_lossy().to_string()]);
    let prep_single = prepare_transfer(
        &single_entry,
        &ext2,
        1_700_000_040_002,
        &cancel,
        Language::ZhHans,
        |_| {},
    )
    .unwrap();
    FtpTransferService::upload_prepared(&prep_single, &ext2, "secret", &cancel, Language::ZhHans, |_, _| {}).unwrap();

    let receiver2 = FtpReceiveService::new(ReceiveStateStore::new(&work.path().join("state2")));
    let mut no_size_events = Vec::new();
    let res2 = receiver2
        .receive_pending_with_progress(&int2, "secret", &cancel, Language::ZhHans, |ev| {
            no_size_events.push(ev);
        })
        .unwrap();
    assert_eq!(res2.received.len(), 1);
    assert!(no_size_events.iter().any(|ev| matches!(
        ev,
        ReceiveProgressEvent::Downloading {
            downloaded_bytes,
            total_bytes: None,
            fraction: None,
            ..
        } if *downloaded_bytes == 128 * 1024
    )));
}

#[test]
fn cancelling_receive_mid_download_preserves_remote_files() {
    let server = MockFtpServer::start(&["/share"]);
    let work = tempdir().unwrap();
    let receive_dir = work.path().join("received");
    let state_dir = work.path().join("state");
    let ext = base_settings(server.port, NetworkMode::External, &receive_dir);
    let int = base_settings(server.port, NetworkMode::Internal, &receive_dir);
    let no_cancel = AtomicBool::new(false);

    let payload = work.path().join("large.bin");
    fs::write(&payload, vec![1u8; 512 * 1024]).unwrap();
    let entry = HistoryEntry::new_files(vec![payload.to_string_lossy().to_string()]);
    let prep = prepare_transfer(
        &entry,
        &ext,
        1_700_000_050_000,
        &no_cancel,
        Language::ZhHans,
        |_| {},
    )
    .unwrap();
    FtpTransferService::upload_prepared(&prep, &ext, "secret", &no_cancel, Language::ZhHans, |_, _| {}).unwrap();

    let receiver = FtpReceiveService::new(ReceiveStateStore::new(&state_dir));
    let cancel = AtomicBool::new(false);
    let res = receiver.receive_pending_with_progress(&int, "secret", &cancel, Language::ZhHans, |ev| {
        if matches!(ev, ReceiveProgressEvent::Downloading { .. }) {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert!(res.is_err());
    // Remote payload & control file must remain intact on FTP server for retry
    let files = server.state.lock().unwrap().files.clone();
    assert!(files.contains_key("/share/system_temp/large"));
    assert!(files.contains_key("/share/system_temp/copy.temp.1700000050000"));
}

#[cfg(unix)]
#[test]
fn overwrite_occupied_aborts_preserves_remote_files_and_succeeds_after_unlock() {
    use std::os::unix::fs::PermissionsExt;

    struct RestorePerms(std::path::PathBuf);
    impl Drop for RestorePerms {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let server = MockFtpServer::start(&["/share"]);
    let work = tempdir().unwrap();
    let receive_dir = work.path().join("received");
    let state_dir = work.path().join("state");
    fs::create_dir_all(&receive_dir).unwrap();
    let _guard = RestorePerms(receive_dir.clone());

    let existing = receive_dir.join("index.vue");
    fs::write(&existing, "<template>original</template>").unwrap();

    let ext = base_settings(server.port, NetworkMode::External, &receive_dir);
    let mut int = base_settings(server.port, NetworkMode::Internal, &receive_dir);
    int.receive_conflict_policy = ReceiveConflictPolicy::Overwrite;
    let cancel = AtomicBool::new(false);

    let src = work.path().join("index.vue");
    fs::write(&src, "<template>updated</template>").unwrap();
    let entry = HistoryEntry::new_files(vec![src.to_string_lossy().to_string()]);
    let prep = prepare_transfer(
        &entry,
        &ext,
        1_700_000_060_000,
        &cancel,
        Language::ZhHans,
        |_| {},
    )
    .unwrap();
    FtpTransferService::upload_prepared(&prep, &ext, "secret", &cancel, Language::ZhHans, |_, _| {})
        .unwrap();

    // Lock receive_dir right before commit_overwrite (after staging & download succeed)
    // to simulate an occupied target that cannot be renamed on Windows.
    let receiver = FtpReceiveService::new(ReceiveStateStore::new(&state_dir));
    let receive_dir_for_cb = receive_dir.clone();
    let first = receiver
        .receive_pending_with_progress(&int, "secret", &cancel, Language::ZhHans, |ev| {
            if matches!(ev, ReceiveProgressEvent::Verifying { .. }) {
                let _ = fs::set_permissions(&receive_dir_for_cb, fs::Permissions::from_mode(0o555));
            }
        })
        .unwrap();

    // Verify read-only permission actually blocks writes (true for all non-root users)
    let readonly_enforced = fs::File::create(receive_dir.join(".perm_probe")).is_err();

    // Restore permissions immediately so cleanup and retry work
    fs::set_permissions(&receive_dir, fs::Permissions::from_mode(0o755)).unwrap();

    if readonly_enforced {
        assert_eq!(first.failures.len(), 1);
        assert!(first.received.is_empty());
        assert!(first.failures[0].reason.contains("远端文件已保留"));
        assert_eq!(
            fs::read_to_string(&existing).unwrap(),
            "<template>original</template>"
        );
        let files = server.state.lock().unwrap().files.clone();
        assert!(files.contains_key("/share/system_temp/index"));
        assert!(files.contains_key("/share/system_temp/copy.temp.1700000060000"));

        // Retry after "closing the occupying program" must succeed and clean remote files
        let retry = receiver
            .receive_pending(&int, "secret", &cancel, Language::ZhHans)
            .unwrap();
        assert_eq!(retry.received.len(), 1);
        assert!(retry.failures.is_empty());
        assert_eq!(
            fs::read_to_string(&existing).unwrap(),
            "<template>updated</template>"
        );
        assert!(server.state.lock().unwrap().files.is_empty());
    }
}

#[test]
fn pasv_retry_recovers_from_dead_port_and_pool_reuses_and_reconnects_session() {
    let server = MockFtpServer::start(&["/share"]);
    let work = tempdir().unwrap();
    let receive_dir = work.path().join("received");
    let state_dir = work.path().join("state");
    fs::create_dir_all(&receive_dir).unwrap();

    let ext = base_settings(server.port, NetworkMode::External, &receive_dir);
    let int = base_settings(server.port, NetworkMode::Internal, &receive_dir);
    let cancel = AtomicBool::new(false);

    // Upload a file while first PASV port is simulated dead/unreachable -> upload must still succeed!
    server.state.lock().unwrap().fail_next_pasv_count = 1;
    let src = work.path().join("hello.txt");
    fs::write(&src, "hello resilient ftp").unwrap();
    let entry = HistoryEntry::new_files(vec![src.to_string_lossy().to_string()]);
    let prep = prepare_transfer(
        &entry,
        &ext,
        1_700_000_070_000,
        &cancel,
        Language::ZhHans,
        |_| {},
    )
    .unwrap();
    FtpTransferService::upload_prepared(&prep, &ext, "secret", &cancel, Language::ZhHans, |_, _| {})
        .unwrap();

    // Reset accept_count and inject dead PASV port during receive; verify session pool reuses 1 TCP connection across 2 polls.
    {
        let mut guard = server.state.lock().unwrap();
        guard.accept_count = 0;
        guard.fail_next_pasv_count = 1;
    }
    let pool = FtpSessionPool::new();
    let receiver = FtpReceiveService::new(ReceiveStateStore::new(&state_dir));

    let poll1 = receiver
        .receive_pending_with_pool(&int, "secret", Some(&pool), &cancel, Language::ZhHans, |_| {})
        .unwrap();
    assert_eq!(poll1.received.len(), 1);
    assert!(poll1.failures.is_empty());
    assert_eq!(server.state.lock().unwrap().accept_count, 1);

    // Second poll must reuse the pooled control session without opening a 2nd TCP connection!
    let poll2 = receiver
        .receive_pending_with_pool(&int, "secret", Some(&pool), &cancel, Language::ZhHans, |_| {})
        .unwrap();
    assert!(poll2.received.is_empty());
    assert_eq!(server.state.lock().unwrap().accept_count, 1);

    // Simulate server closing the idle control socket after NLST -> 3rd poll runs cleanly,
    // and 4th poll transparently detects the dead cached socket and reconnects once!
    server.state.lock().unwrap().drop_after_nlst = true;
    let _ = receiver
        .receive_pending_with_pool(&int, "secret", Some(&pool), &cancel, Language::ZhHans, |_| {})
        .unwrap();
    server.state.lock().unwrap().drop_after_nlst = false;
    let poll4 = receiver
        .receive_pending_with_pool(&int, "secret", Some(&pool), &cancel, Language::ZhHans, |_| {})
        .unwrap();
    assert!(poll4.received.is_empty());
    assert_eq!(server.state.lock().unwrap().accept_count, 2);
}
