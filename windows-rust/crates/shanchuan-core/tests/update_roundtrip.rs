use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;

use p256::ecdsa::signature::Signer;
use p256::ecdsa::{DerSignature, SigningKey};
use p256::pkcs8::EncodePublicKey;
use serde_json::json;
use shanchuan_core::i18n::Language;
use shanchuan_core::models::{AppSettings, NetworkMode};
use shanchuan_core::updater::{
    apply_verified_update_to_exe, cleanup_old_update_binaries, discover_internal_update,
    download_discovered_update, receive_internal_update, relay_update_to_ftp, sha256_bytes_hex,
    ReleaseVersion, UpdateManifestVerifier, UpdateStore, DEFAULT_PUBLIC_KEY_PEM, MANIFEST_NAME,
    RUST_ASSET_KIND, RUST_EXECUTABLE_NAME, SIGNATURE_NAME,
};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

#[derive(Default)]
struct MockFtpState {
    dirs: HashSet<String>,
    files: HashMap<String, Vec<u8>>,
    upload_order: Vec<String>,
    delete_count: usize,
}

struct MockUpdateFtp {
    port: u16,
    state: Arc<Mutex<MockFtpState>>,
}

impl MockUpdateFtp {
    fn start(initial_dirs: &[&str]) -> Self {
        let mut st = MockFtpState::default();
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
                thread::spawn(move || handle_ftp(stream, st));
            }
        });
        Self { port, state }
    }
}

fn norm(cwd: &str, arg: &str) -> String {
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

fn handle_ftp(stream: TcpStream, state: Arc<Mutex<MockFtpState>>) {
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let _ = writer.write_all(b"220 Mock Update FTP\r\n");

    let mut cwd = "/".to_string();
    let mut pasv: Option<TcpListener> = None;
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
                let _ = writer.write_all(b"331 OK\r\n");
            }
            "PASS" => {
                let _ = writer.write_all(b"230 OK\r\n");
            }
            "TYPE" => {
                let _ = writer.write_all(b"200 OK\r\n");
            }
            "CWD" => {
                let target = norm(&cwd, arg);
                if state.lock().unwrap().dirs.contains(&target) {
                    cwd = target;
                    let _ = writer.write_all(b"250 OK\r\n");
                } else {
                    let _ = writer.write_all(b"550 No such dir\r\n");
                }
            }
            "MKD" => {
                let target = norm(&cwd, arg);
                state.lock().unwrap().dirs.insert(target);
                let _ = writer.write_all(b"257 Created\r\n");
            }
            "PASV" => {
                let dl = TcpListener::bind("127.0.0.1:0").unwrap();
                let p = dl.local_addr().unwrap().port();
                pasv = Some(dl);
                let _ = writer.write_all(
                    format!("227 Entering Passive Mode (127,0,0,1,{},{})\r\n", p / 256, p % 256)
                        .as_bytes(),
                );
            }
            "STOR" => {
                let target = norm(&cwd, arg);
                if let Some(dl) = pasv.take() {
                    let _ = writer.write_all(b"150 Data\r\n");
                    if let Ok((mut ds, _)) = dl.accept() {
                        let mut buf = Vec::new();
                        let _ = ds.read_to_end(&mut buf);
                        let mut st = state.lock().unwrap();
                        st.upload_order.push(target.clone());
                        st.files.insert(target, buf);
                        let _ = writer.write_all(b"226 Done\r\n");
                    }
                }
            }
            "NLST" => {
                let target = norm(&cwd, arg);
                if let Some(dl) = pasv.take() {
                    let st = state.lock().unwrap();
                    if !st.dirs.contains(&target) {
                        let _ = writer.write_all(b"550 No such dir\r\n");
                        continue;
                    }
                    let prefix = if target == "/" {
                        "/".to_string()
                    } else {
                        format!("{target}/")
                    };
                    let mut children: HashSet<String> = HashSet::new();
                    for k in st.files.keys().chain(st.dirs.iter()) {
                        if let Some(rest) = k.strip_prefix(&prefix) {
                            if !rest.is_empty() && !rest.contains('/') {
                                children.insert(rest.to_string());
                            }
                        }
                    }
                    drop(st);
                    let _ = writer.write_all(b"150 Listing\r\n");
                    if let Ok((mut ds, _)) = dl.accept() {
                        for name in children {
                            let _ = ds.write_all(format!("{name}\r\n").as_bytes());
                        }
                        let _ = writer.write_all(b"226 Done\r\n");
                    }
                }
            }
            "RETR" => {
                let target = norm(&cwd, arg);
                if let Some(dl) = pasv.take() {
                    let data = state.lock().unwrap().files.get(&target).cloned();
                    if let Some(bytes) = data {
                        let _ = writer.write_all(b"150 Data\r\n");
                        if let Ok((mut ds, _)) = dl.accept() {
                            let _ = ds.write_all(&bytes);
                            let _ = writer.write_all(b"226 Done\r\n");
                        }
                    } else {
                        let _ = writer.write_all(b"550 Not found\r\n");
                    }
                }
            }
            "DELE" => {
                state.lock().unwrap().delete_count += 1;
                let _ = writer.write_all(b"550 Forbidden in test\r\n");
            }
            "QUIT" => {
                let _ = writer.write_all(b"221 Bye\r\n");
                break;
            }
            _ => {
                let _ = writer.write_all(b"502 Unsupported\r\n");
            }
        }
    }
}

fn make_test_signing_key() -> (SigningKey, String) {
    // Deterministic synthetic P-256 test scalar (never used in production).
    let scalar: [u8; 32] = [0x2Au8; 32];
    let key = SigningKey::from_bytes((&scalar).into()).unwrap();
    let pem = key
        .verifying_key()
        .to_public_key_pem(p256::pkcs8::LineEnding::LF)
        .unwrap();
    (key, pem)
}

fn create_rust_zip(path: &Path, exe_bytes: &[u8]) {
    let file = File::create(path).unwrap();
    let mut writer = ZipWriter::new(file);
    writer
        .start_file(RUST_EXECUTABLE_NAME, SimpleFileOptions::default())
        .unwrap();
    writer.write_all(exe_bytes).unwrap();
    writer.finish().unwrap();
}

fn sign_manifest(
    key: &SigningKey,
    version: &str,
    notes: &str,
    zip_name: &str,
    zip_bytes: &[u8],
) -> (Vec<u8>, Vec<u8>) {
    let manifest = json!({
        "schemaVersion": 1,
        "product": "Shanchuan",
        "channel": "stable",
        "version": version,
        "releaseNotes": notes,
        "assets": [
            {
                "platform": "windows",
                "arch": "x64",
                "kind": RUST_ASSET_KIND,
                "name": zip_name,
                "size": zip_bytes.len(),
                "sha256": sha256_bytes_hex(zip_bytes),
            }
        ]
    });
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let sig: DerSignature = key.sign(&bytes);
    (bytes, sig.as_bytes().to_vec())
}

#[test]
fn embedded_public_key_matches_canonical_repo_key_and_verifies_shared_fixture() {
    let verifier = UpdateManifestVerifier::default_embedded(Language::ZhHans).unwrap();
    let _ = verifier;

    // Verify embedded PEM matches top-level Resources/update-public-key.pem when run inside repo.
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let canonical_key = repo_root.join("Resources/update-public-key.pem");
    if canonical_key.exists() {
        let canonical = fs::read_to_string(&canonical_key).unwrap();
        assert_eq!(DEFAULT_PUBLIC_KEY_PEM.trim(), canonical.trim());
    }

    // Verify cross-platform P-256 OpenSSL/Swift/.NET fixture if present.
    let fixture_dir = repo_root.join("Fixtures/Updates");
    if fixture_dir.exists() {
        let pem = fs::read_to_string(fixture_dir.join("public-key.pem")).unwrap();
        let manifest = fs::read(fixture_dir.join("manifest.json")).unwrap();
        let sig = fs::read(fixture_dir.join("manifest.sig")).unwrap();
        let fixture_verifier = UpdateManifestVerifier::from_pem(&pem, Language::ZhHans).unwrap();
        let parsed = fixture_verifier
            .verify(&manifest, &sig, "stable", Language::ZhHans)
            .unwrap();
        assert!(ReleaseVersion::is_valid(&parsed.version));
    }
}

#[test]
fn verifier_rejects_tampered_signature_duplicate_keys_and_invalid_zip() {
    let (signing_key, pub_pem) = make_test_signing_key();
    let verifier = UpdateManifestVerifier::from_pem(&pub_pem, Language::ZhHans).unwrap();
    let work = tempdir().unwrap();

    let zip_path = work.path().join("Shanchuan-rust-win-x64.zip");
    create_rust_zip(&zip_path, b"MZ-SYNTHETIC-EXE-DATA");
    let zip_bytes = fs::read(&zip_path).unwrap();
    let (manifest_bytes, sig_bytes) = sign_manifest(
        &signing_key,
        "0.3.0",
        "release notes",
        "Shanchuan-rust-win-x64.zip",
        &zip_bytes,
    );

    // Valid passes
    assert_eq!(
        verifier
            .verify(&manifest_bytes, &sig_bytes, "stable", Language::ZhHans)
            .unwrap()
            .version,
        "0.3.0"
    );

    // Tampered payload fails P-256 signature verification
    let mut tampered = manifest_bytes.clone();
    tampered[0] = b' ';
    assert!(verifier
        .verify(&tampered, &sig_bytes, "stable", Language::ZhHans)
        .is_err());

    // Wrong channel fails
    assert!(verifier
        .verify(&manifest_bytes, &sig_bytes, "test", Language::ZhHans)
        .is_err());

    // Duplicate JSON keys rejected even if signed
    let dup_json = br#"{"schemaVersion":1,"schemaVersion":1,"product":"Shanchuan","channel":"stable","version":"0.3.0","releaseNotes":"","assets":[]}"#;
    let dup_sig: DerSignature = signing_key.sign(dup_json);
    assert!(verifier
        .verify(dup_json, dup_sig.as_bytes(), "stable", Language::ZhHans)
        .is_err());

    // Non-PE executable inside ZIP rejected during bundle commit
    let bad_zip = work.path().join("bad.zip");
    create_rust_zip(&bad_zip, b"NOT-A-PE-BINARY");
    let bad_bytes = fs::read(&bad_zip).unwrap();
    let (bad_m, bad_s) = sign_manifest(
        &signing_key,
        "0.3.1",
        "notes",
        "Shanchuan-rust-win-x64.zip",
        &bad_bytes,
    );
    let store = UpdateStore::new(&work.path().join("store"));
    let cancel = AtomicBool::new(false);
    assert!(store
        .commit_verified_bundle(&bad_m, &bad_s, &bad_zip, &verifier, &cancel, Language::ZhHans)
        .is_err());
}

#[test]
fn full_external_relay_to_ftp_intranet_readonly_receive_and_atomic_exe_swap() {
    let ftp = MockUpdateFtp::start(&["/share"]);
    let (signing_key, pub_pem) = make_test_signing_key();
    let verifier = UpdateManifestVerifier::from_pem(&pub_pem, Language::ZhHans).unwrap();
    let work = tempdir().unwrap();
    let cancel = AtomicBool::new(false);

    // 1. Create a signed 0.3.0 Windows Rust update bundle on External side
    let new_exe_payload = [b"MZ-SHANCHUAN-0.3.0-".as_slice(), &vec![0xABu8; 96 * 1024]].concat();
    let staged_zip = work.path().join("Shanchuan-rust-win-x64.zip");
    create_rust_zip(&staged_zip, &new_exe_payload);
    let zip_bytes = fs::read(&staged_zip).unwrap();
    let (manifest_bytes, sig_bytes) = sign_manifest(
        &signing_key,
        "0.3.0",
        "支持内网自动更新与实时接收进度",
        "Shanchuan-rust-win-x64.zip",
        &zip_bytes,
    );

    let ext_store = UpdateStore::new(&work.path().join("ext-data"));
    let verified_ext = ext_store
        .commit_verified_bundle(
            &manifest_bytes,
            &sig_bytes,
            &staged_zip,
            &verifier,
            &cancel,
            Language::ZhHans,
        )
        .unwrap();

    let ext_settings = AppSettings {
        host: "127.0.0.1".to_string(),
        port: ftp.port,
        username: "tester".to_string(),
        directory: "/share".to_string(),
        network_mode: NetworkMode::External,
        ..Default::default()
    };

    // 2. Relay from External -> FTP (signature uploaded LAST; second relay deduplicates)
    let first_relayed = relay_update_to_ftp(
        &ext_store,
        &verified_ext,
        &verifier,
        &ext_settings,
        "secret",
        "",
        &cancel,
        Language::ZhHans,
    )
    .unwrap();
    assert!(first_relayed);

    let upload_order = ftp.state.lock().unwrap().upload_order.clone();
    assert_eq!(upload_order.len(), 3);
    assert!(upload_order[0].ends_with("/Shanchuan-rust-win-x64.zip"));
    assert!(upload_order[1].ends_with(&format!("/{MANIFEST_NAME}")));
    assert!(upload_order[2].ends_with(&format!("/{SIGNATURE_NAME}")));

    let second_relayed = relay_update_to_ftp(
        &ext_store,
        &verified_ext,
        &verifier,
        &ext_settings,
        "secret",
        "",
        &cancel,
        Language::ZhHans,
    )
    .unwrap();
    assert!(!second_relayed);

    // Also plant an incomplete newer 0.3.1 batch (missing .sig) to verify intranet ignores it!
    {
        let mut st = ftp.state.lock().unwrap();
        st.dirs
            .insert("/share/shanchuan_updates/stable/win-rust-x64/0.3.1".to_string());
        st.dirs.insert(
            "/share/shanchuan_updates/stable/win-rust-x64/0.3.1/0123456789abcdef0123456789abcdef"
                .to_string(),
        );
        st.files.insert(
            "/share/shanchuan_updates/stable/win-rust-x64/0.3.1/0123456789abcdef0123456789abcdef/update-manifest.json"
                .to_string(),
            b"incomplete".to_vec(),
        );
    }

    // 3. Intranet client receives 0.3.0 read-only from FTP with progress reporting
    let int_store = UpdateStore::new(&work.path().join("int-data"));
    let int_settings = AppSettings {
        network_mode: NetworkMode::Internal,
        ..ext_settings.clone()
    };
    let mut progress_events = Vec::new();
    let received = receive_internal_update(
        &int_store,
        &verifier,
        "0.2.5",
        &int_settings,
        "secret",
        &cancel,
        Language::ZhHans,
        |p| progress_events.push(p),
    )
    .unwrap()
    .expect("should discover signed 0.3.0 update");

    assert_eq!(received.manifest.version, "0.3.0");
    assert_eq!(received.manifest.release_notes, "支持内网自动更新与实时接收进度");
    assert!(progress_events.iter().any(|p| !p.is_verifying));
    assert!(progress_events.iter().any(|p| p.is_verifying));
    // Intranet MUST NOT delete shared FTP update files!
    assert_eq!(ftp.state.lock().unwrap().delete_count, 0);

    // 4. Restoring from local cache across restart succeeds on 0.2.5, returns None on 0.3.0
    let restored = int_store
        .load_verified_candidate("0.2.5", &verifier, &cancel, Language::ZhHans)
        .unwrap()
        .expect("cached 0.3.0 candidate must restore");
    assert_eq!(restored.manifest.version, "0.3.0");
    assert!(int_store
        .load_verified_candidate("0.3.0", &verifier, &cancel, Language::ZhHans)
        .unwrap()
        .is_none());

    // 5. Atomic executable self-replace + startup cleanup
    let install_dir = work.path().join("install");
    fs::create_dir_all(&install_dir).unwrap();
    let exe_path = install_dir.join(RUST_EXECUTABLE_NAME);
    fs::write(&exe_path, b"MZ-OLD-0.2.5").unwrap();

    let backup = apply_verified_update_to_exe(
        &restored.cache_dir,
        &exe_path,
        "0.2.5",
        &verifier,
        Language::ZhHans,
    )
    .unwrap();
    assert_eq!(fs::read(&exe_path).unwrap(), new_exe_payload);
    assert_eq!(fs::read(&backup).unwrap(), b"MZ-OLD-0.2.5");

    cleanup_old_update_binaries(&install_dir);
    assert!(!backup.exists());
    assert_eq!(fs::read(&exe_path).unwrap(), new_exe_payload);

    // 6. Tampered cache must fail re-verification before touching installed exe
    fs::write(restored.cache_dir.join("Shanchuan-rust-win-x64.zip"), b"TAMPERED").unwrap();
    assert!(apply_verified_update_to_exe(
        &restored.cache_dir,
        &exe_path,
        "0.2.5",
        &verifier,
        Language::ZhHans,
    )
    .is_err());
    assert_eq!(fs::read(&exe_path).unwrap(), new_exe_payload);
}

#[test]
fn two_stage_internal_discover_skip_and_download_with_progress() {
    let ftp = MockUpdateFtp::start(&["/share"]);
    let (signing_key, pub_pem) = make_test_signing_key();
    let verifier = UpdateManifestVerifier::from_pem(&pub_pem, Language::ZhHans).unwrap();
    let work = tempdir().unwrap();
    let cancel = AtomicBool::new(false);

    // Stage a signed 0.3.2 update on the shared FTP.
    let new_exe = [b"MZ-SHANCHUAN-0.3.2-".as_slice(), &vec![0xCDu8; 64 * 1024]].concat();
    let staged_zip = work.path().join("Shanchuan-rust-win-x64.zip");
    create_rust_zip(&staged_zip, &new_exe);
    let zip_bytes = fs::read(&staged_zip).unwrap();
    let (manifest_bytes, sig_bytes) = sign_manifest(
        &signing_key,
        "0.3.2",
        "1. 新增极简版本指示与顶部更新提示条\n2. 支持跳过此版本与后台下载",
        "Shanchuan-rust-win-x64.zip",
        &zip_bytes,
    );

    let ext_store = UpdateStore::new(&work.path().join("ext-data"));
    let verified_ext = ext_store
        .commit_verified_bundle(
            &manifest_bytes,
            &sig_bytes,
            &staged_zip,
            &verifier,
            &cancel,
            Language::ZhHans,
        )
        .unwrap();
    let settings = AppSettings {
        host: "127.0.0.1".to_string(),
        port: ftp.port,
        username: "tester".to_string(),
        directory: "/share".to_string(),
        network_mode: NetworkMode::External,
        ..Default::default()
    };
    assert!(relay_update_to_ftp(
        &ext_store,
        &verified_ext,
        &verifier,
        &settings,
        "secret",
        "",
        &cancel,
        Language::ZhHans,
    )
    .unwrap());

    // 1. Stage 1: discover_internal_update fetches & verifies only manifest+sig (not ZIP).
    let int_store = UpdateStore::new(&work.path().join("int-data"));
    let int_settings = AppSettings {
        network_mode: NetworkMode::Internal,
        ..settings
    };
    let discovered = discover_internal_update(
        &int_store,
        &verifier,
        "0.2.5",
        &int_settings,
        "secret",
        &cancel,
        Language::ZhHans,
    )
    .unwrap()
    .expect("should discover signed 0.3.2 update");
    assert_eq!(discovered.manifest.version, "0.3.2");
    assert!(discovered.manifest.release_notes.contains("后台下载"));
    assert_eq!(discovered.asset.size, zip_bytes.len() as u64);
    assert!(
        int_store
            .load_verified_candidate("0.2.5", &verifier, &cancel, Language::ZhHans)
            .unwrap()
            .is_none(),
        "发现阶段不应提前下载 ZIP 缓存"
    );

    // 2. Persist skipped_version cleanly across reloads.
    int_store
        .set_skipped_version(Some("0.3.2".to_string()))
        .unwrap();
    assert_eq!(
        int_store.load_state().skipped_version.as_deref(),
        Some("0.3.2")
    );
    int_store.set_skipped_version(None).unwrap();
    assert!(int_store.load_state().skipped_version.is_none());

    // 3. Stage 2: user clicks Update -> download_discovered_update streams progress, verifies & caches.
    let mut progress_events = Vec::new();
    let verified = download_discovered_update(
        &int_store,
        &discovered,
        &verifier,
        &int_settings,
        "secret",
        &cancel,
        Language::ZhHans,
        |p| progress_events.push(p),
    )
    .unwrap();
    assert_eq!(verified.manifest.version, "0.3.2");
    assert!(progress_events.iter().any(|p| !p.is_verifying));
    assert!(progress_events.iter().any(|p| p.is_verifying));

    let restored = int_store
        .load_verified_candidate("0.2.5", &verifier, &cancel, Language::ZhHans)
        .unwrap()
        .expect("下载完成后应持久化为已验签候选版本");
    assert_eq!(restored.manifest.version, "0.3.2");
    assert_eq!(ftp.state.lock().unwrap().delete_count, 0);
}
