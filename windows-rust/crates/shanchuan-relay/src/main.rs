use std::collections::HashMap;
use std::env;
use std::fs;
use std::process;
use std::time::Duration;

use shanchuan_relay::{run_relay_server_blocking, RelayServerConfig};

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut file_vars: HashMap<String, String> = HashMap::new();

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return;
            }
            "--env-file" => {
                let Some(path) = args.get(i + 1) else {
                    eprintln!("error: --env-file requires a file path");
                    process::exit(2);
                };
                match load_env_file(path) {
                    Ok(vars) => file_vars.extend(vars),
                    Err(err) => {
                        eprintln!("error: {err}");
                        process::exit(2);
                    }
                }
                i += 2;
            }
            other => {
                eprintln!("error: unknown argument '{other}'");
                print_usage();
                process::exit(2);
            }
        }
    }

    let get = |key: &str| -> Option<String> {
        env::var(key)
            .ok()
            .or_else(|| file_vars.get(key).cloned())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };

    let bind_addr = get("SHANCHUAN_RELAY_BIND").unwrap_or_else(|| "127.0.0.1:18443".to_string());
    let allow_any_bind = get("SHANCHUAN_RELAY_ALLOW_ANY_BIND")
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let Some(auth_token) = get("SHANCHUAN_RELAY_TOKEN") else {
        eprintln!("error: SHANCHUAN_RELAY_TOKEN is required");
        process::exit(2);
    };
    let Some(ftp_host) = get("SHANCHUAN_FTP_HOST") else {
        eprintln!("error: SHANCHUAN_FTP_HOST is required");
        process::exit(2);
    };
    let ftp_port: u16 = get("SHANCHUAN_FTP_PORT")
        .and_then(|s| s.parse().ok())
        .unwrap_or(21);
    let Some(ftp_username) = get("SHANCHUAN_FTP_USER") else {
        eprintln!("error: SHANCHUAN_FTP_USER is required");
        process::exit(2);
    };
    let Some(ftp_password) = get("SHANCHUAN_FTP_PASSWORD") else {
        eprintln!("error: SHANCHUAN_FTP_PASSWORD is required");
        process::exit(2);
    };
    let default_dir = get("SHANCHUAN_FTP_BASE_DIR").unwrap_or_else(|| "/".to_string());
    let allowed_dir_prefixes: Vec<String> = match get("SHANCHUAN_FTP_ALLOWED_DIRS") {
        Some(raw) => raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        None => {
            let mut dirs = vec![default_dir.clone()];
            if default_dir != "/jiemi" && default_dir != "/" {
                dirs.push("/jiemi".to_string());
            }
            dirs
        }
    };
    let max_concurrent_uploads: usize = get("SHANCHUAN_RELAY_MAX_CONCURRENT")
        .and_then(|s| s.parse().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(16);

    let config = RelayServerConfig {
        bind_addr,
        allow_any_bind,
        auth_token,
        ftp_host,
        ftp_port,
        ftp_username,
        ftp_password,
        default_dir,
        allowed_dir_prefixes,
        max_concurrent_uploads,
        ftp_connect_timeout: Duration::from_secs(10),
        ftp_io_timeout: Duration::from_secs(60),
    };

    if let Err(err) = run_relay_server_blocking(config) {
        eprintln!("[shanchuan-relay] fatal: {err}");
        process::exit(1);
    }
}

fn load_env_file(path: &str) -> Result<HashMap<String, String>, String> {
    let content = fs::read_to_string(path).map_err(|e| format!("failed to read '{path}': {e}"))?;
    let mut map = HashMap::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("{path}:{}: invalid KEY=VALUE line", idx + 1));
        };
        let key = k.trim().to_string();
        let mut val = v.trim().to_string();
        if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            val = val[1..val.len() - 1].to_string();
        }
        map.insert(key, val);
    }
    Ok(map)
}

fn print_usage() {
    eprintln!(
        "shanchuan-relay — zero-disk streaming HTTP-to-FTP relay agent for office LAN nodes\n\
         \n\
         Usage:\n\
           shanchuan-relay [--env-file /path/to/shanchuan-relay.env]\n\
         \n\
         Environment variables:\n\
           SHANCHUAN_RELAY_BIND             Bind host:port (default 127.0.0.1:18443; use Tailscale IP)\n\
           SHANCHUAN_RELAY_TOKEN            Shared Bearer token (required)\n\
           SHANCHUAN_FTP_HOST               Company LAN FTP host, e.g. 10.10.18.5 (required)\n\
           SHANCHUAN_FTP_PORT               FTP port (default 21)\n\
           SHANCHUAN_FTP_USER               FTP username (required)\n\
           SHANCHUAN_FTP_PASSWORD           FTP password (required)\n\
           SHANCHUAN_FTP_BASE_DIR           Default FTP directory for health checks (default /)\n\
           SHANCHUAN_FTP_ALLOWED_DIRS       Comma-separated allowlisted FTP prefixes (default BASE_DIR,/jiemi)\n\
           SHANCHUAN_RELAY_MAX_CONCURRENT   Max concurrent uploads (default 16)\n\
           SHANCHUAN_RELAY_ALLOW_ANY_BIND   Set true to allow 0.0.0.0 / :: bind (default false)"
    );
}
