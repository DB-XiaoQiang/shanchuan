use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use md5::{Digest, Md5};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::exclusions::DirectoryExclusions;
use crate::i18n::{tr, tr_fmt, Language};
use crate::models::{
    validate_protocol_name, validate_remote_directory, AppSettings, HistoryEntry, HistoryKind,
};
use crate::progress::{PrepareProgress, PrepareStage};

const OFFICE_EXTENSIONS: &[&str] = &["doc", "docx", "xls", "xlsx", "ppt", "pptx"];

#[derive(Debug, Clone)]
pub struct PreparedUpload {
    pub local_path: PathBuf,
    pub remote_name: String,
    pub directory: String,
    pub size: u64,
}

#[derive(Debug)]
pub struct PreparedTransfer {
    temporary_root: PathBuf,
    pub files: Vec<PreparedUpload>,
    pub excluded_item_count: usize,
    pub grouped_file_folders: Vec<String>,
}

impl Drop for PreparedTransfer {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temporary_root);
    }
}

struct Md5Writer<W: Write> {
    inner: W,
    hasher: Md5,
    written: u64,
}

impl<W: Write> Md5Writer<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Md5::new(),
            written: 0,
        }
    }

    fn finish(mut self) -> io::Result<(String, u64)> {
        self.inner.flush()?;
        let digest = self.hasher.finalize();
        let hex = digest.iter().map(|b| format!("{b:02x}")).collect::<String>();
        Ok((hex, self.written))
    }
}

impl<W: Write> Write for Md5Writer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
            self.written = self.written.saturating_add(n as u64);
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[derive(Clone)]
struct FileSpec {
    path: PathBuf,
    name: String,
    directory: String,
    is_folder: bool,
    is_marked: bool,
    members: Vec<PathBuf>,
}

pub fn prepare_transfer<F>(
    entry: &HistoryEntry,
    settings: &AppSettings,
    timestamp_ms: i64,
    cancel: &AtomicBool,
    lang: Language,
    mut on_progress: F,
) -> Result<PreparedTransfer, String>
where
    F: FnMut(PrepareProgress),
{
    check_cancel(cancel, lang)?;
    if let Some(err) = validate_protocol_name(&settings.text_remote_name, lang) {
        return Err(err);
    }
    if let Some(err) = validate_remote_directory(&settings.directory, lang) {
        return Err(err);
    }

    let system_dir = format!("{}/system_temp", settings.directory.trim_end_matches('/'));
    let control_name = format!("{}.{}", settings.text_remote_name, timestamp_ms);
    let mut specs: Vec<FileSpec> = Vec::new();
    let mut entities: HashSet<String> = HashSet::new();

    on_progress(PrepareProgress {
        stage: PrepareStage::Scanning,
        processed_files: 0,
        processed_bytes: 0,
        excluded_count: 0,
    });

    if entry.kind != HistoryKind::Text {
        if entry.paths.is_empty() {
            return Err(tr(lang, "err.empty_files"));
        }
        for raw_path in &entry.paths {
            check_cancel(cancel, lang)?;
            let path = PathBuf::from(raw_path);
            let meta = fs::symlink_metadata(&path)
                .map_err(|_| tr_fmt(lang, "err.file_not_found", &[raw_path]))?;
            if is_symlink_or_reparse(&meta) {
                return Err(tr_fmt(lang, "err.symlink_not_supported", &[raw_path]));
            }
            let is_folder = meta.is_dir();
            if !is_folder && !meta.is_file() {
                return Err(tr_fmt(lang, "err.file_not_found", &[raw_path]));
            }
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| tr_fmt(lang, "err.invalid_name", &[raw_path]))?
                .to_string();
            if let Some(err) = validate_protocol_name(&name, lang) {
                return Err(err);
            }
            let is_office = !is_folder && is_office_file(&name);
            let is_marked = is_office && settings.auto_decrypt && has_decrypt_marker(&path)?;
            let remote = if is_folder || is_office {
                name.clone()
            } else {
                remove_extension(&name)
            };
            if let Some(err) = validate_protocol_name(&remote, lang) {
                return Err(err);
            }

            let directory = if is_marked {
                if let Some(err) = validate_remote_directory(&settings.decrypt_prefix, lang) {
                    return Err(err);
                }
                let tail = settings
                    .directory
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .next_back();
                match tail {
                    Some(t) => format!("{}/{}", settings.decrypt_prefix.trim_end_matches('/'), t),
                    None => settings.decrypt_prefix.trim_end_matches('/').to_string(),
                }
            } else {
                system_dir.clone()
            };

            let key = format!("{directory}/{remote}");
            if key == format!("{system_dir}/{control_name}") {
                return Err(tr_fmt(lang, "err.duplicate_entity", &[&remote]));
            }
            entities.insert(key);
            specs.push(FileSpec {
                path,
                name,
                directory,
                is_folder,
                is_marked,
                members: Vec::new(),
            });
        }
    }

    // Group ordinary non-Office files with colliding remote stems into a single folder archive,
    // matching macOS TransferProtocol behavior.
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, spec) in specs.iter().enumerate() {
        let remote = if spec.is_folder || is_office_file(&spec.name) {
            spec.name.clone()
        } else {
            remove_extension(&spec.name)
        };
        let key = format!("{}/{remote}", spec.directory);
        groups.entry(key).or_default().push(idx);
    }

    let mut handled: HashSet<usize> = HashSet::new();
    let mut resolved: Vec<FileSpec> = Vec::with_capacity(specs.len());
    for idx in 0..specs.len() {
        if handled.contains(&idx) {
            continue;
        }
        let spec = &specs[idx];
        let remote = if spec.is_folder || is_office_file(&spec.name) {
            spec.name.clone()
        } else {
            remove_extension(&spec.name)
        };
        let key = format!("{}/{remote}", spec.directory);
        let indices = &groups[&key];
        for &i in indices {
            handled.insert(i);
        }
        if indices.len() == 1 {
            resolved.push(spec.clone());
            continue;
        }
        let members: Vec<&FileSpec> = indices.iter().map(|&i| &specs[i]).collect();
        let unique_names: HashSet<&str> = members.iter().map(|m| m.name.as_str()).collect();
        let can_group = members
            .iter()
            .all(|m| !m.is_folder && !m.is_marked && !is_office_file(&m.name))
            && unique_names.len() == members.len();
        if !can_group {
            return Err(tr_fmt(lang, "err.duplicate_entity", &[&remote]));
        }
        let mut group_name;
        loop {
            let short = Uuid::new_v4().simple().to_string();
            group_name = format!("闪传多格式-{timestamp_ms}-{}", &short[..8]);
            if entities.insert(format!("{system_dir}/{group_name}")) {
                break;
            }
        }
        resolved.push(FileSpec {
            path: spec.path.clone(),
            name: group_name,
            directory: system_dir.clone(),
            is_folder: true,
            is_marked: false,
            members: members.iter().map(|m| m.path.clone()).collect(),
        });
    }
    specs = resolved;

    let exclusions = DirectoryExclusions::parse(&settings.directory_exclusion_rules, lang)?;
    let root = std::env::temp_dir().join(format!("shanchuan-rust-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;

    let compression_level = if settings.fast_compression {
        Some(1)
    } else {
        Some(6)
    };

    let build_result = (|| -> Result<PreparedTransfer, String> {
        let mut uploads: Vec<PreparedUpload> = Vec::with_capacity(specs.len() + 1);
        let mut manifest: Vec<String> = Vec::with_capacity(specs.len());
        let mut excluded_item_count = 0usize;
        let mut grouped_file_folders: Vec<String> = Vec::new();

        for (index, spec) in specs.iter().enumerate() {
            check_cancel(cancel, lang)?;
            let (payload, remote, hash, size) = if spec.is_folder {
                let payload = root.join(format!("archive-{index}"));
                let (hash, size, excluded) = if spec.members.is_empty() {
                    stream_directory_to_zip_with_md5(
                        &spec.path,
                        &payload,
                        &exclusions,
                        compression_level,
                        cancel,
                        lang,
                        &mut on_progress,
                    )?
                } else {
                    grouped_file_folders.push(spec.name.clone());
                    stream_files_to_zip_with_md5(
                        &spec.members,
                        &payload,
                        compression_level,
                        cancel,
                        lang,
                        &mut on_progress,
                    )?
                };
                excluded_item_count += excluded;
                (payload, spec.name.clone(), hash, size)
            } else {
                on_progress(PrepareProgress {
                    stage: PrepareStage::Copying,
                    processed_files: index + 1,
                    processed_bytes: 0,
                    excluded_count: excluded_item_count,
                });
                let payload = root.join(format!("payload-{index}"));
                let (hash, size) = copy_file_with_md5(&spec.path, &payload, cancel, lang)?;
                let remote = if is_office_file(&spec.name) {
                    spec.name.clone()
                } else {
                    remove_extension(&spec.name)
                };
                (payload, remote, hash, size)
            };

            let prefix = if spec.is_folder {
                "folder:"
            } else if spec.is_marked {
                "877D1C:"
            } else {
                ""
            };
            manifest.push(format!("{prefix}{}|{}", spec.name, hash));
            uploads.push(PreparedUpload {
                local_path: payload,
                remote_name: remote,
                directory: spec.directory.clone(),
                size,
            });
        }

        on_progress(PrepareProgress {
            stage: PrepareStage::Control,
            processed_files: specs.len(),
            processed_bytes: uploads.iter().map(|u| u.size).sum(),
            excluded_count: excluded_item_count,
        });

        let content = if entry.kind == HistoryKind::Text {
            entry.content.clone()
        } else {
            format!("file={}\r\n{}", manifest.join(","), timestamp_ms)
        };
        check_cancel(cancel, lang)?;
        let control_path = root.join("control");
        let control_bytes = content.as_bytes();
        fs::write(&control_path, control_bytes).map_err(|e| e.to_string())?;
        uploads.push(PreparedUpload {
            local_path: control_path,
            remote_name: control_name,
            directory: system_dir,
            size: control_bytes.len() as u64,
        });

        Ok(PreparedTransfer {
            temporary_root: root.clone(),
            files: uploads,
            excluded_item_count,
            grouped_file_folders,
        })
    })();

    if build_result.is_err() {
        let _ = fs::remove_dir_all(&root);
    }
    build_result
}

/// Streams a directory directly into a ZIP archive while filtering excluded entries
/// (zero temporary staging directory copy), then computes MD5 from the hot OS page cache.
fn stream_directory_to_zip_with_md5<F>(
    source: &Path,
    destination: &Path,
    rules: &DirectoryExclusions,
    compression_level: Option<i64>,
    cancel: &AtomicBool,
    lang: Language,
    on_progress: &mut F,
) -> Result<(String, u64, usize), String>
where
    F: FnMut(PrepareProgress),
{
    let file = File::options()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|e| e.to_string())?;
    let mut zip = ZipWriter::new(BufWriter::with_capacity(256 * 1024, file));

    let file_opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(compression_level);
    let dir_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

    let mut excluded = 0usize;
    let mut processed_files = 0usize;
    let mut processed_bytes = 0u64;
    let mut buf = vec![0u8; 256 * 1024];

    #[allow(clippy::too_many_arguments)]
    fn walk<W: Write + io::Seek, F: FnMut(PrepareProgress)>(
        dir: &Path,
        prefix: &str,
        rules: &DirectoryExclusions,
        zip: &mut ZipWriter<W>,
        file_opts: SimpleFileOptions,
        dir_opts: SimpleFileOptions,
        cancel: &AtomicBool,
        lang: Language,
        excluded: &mut usize,
        processed_files: &mut usize,
        processed_bytes: &mut u64,
        buf: &mut [u8],
        on_progress: &mut F,
    ) -> Result<(), String> {
        check_cancel(cancel, lang)?;
        let mut entries: Vec<_> = fs::read_dir(dir)
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            check_cancel(cancel, lang)?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let relative = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if is_symlink_or_reparse(&meta) {
                return Err(tr_fmt(lang, "err.dir_symlink_not_supported", &[&relative]));
            }
            let is_dir = meta.is_dir();
            if rules.excludes(&relative, is_dir) {
                *excluded += 1;
                continue;
            }
            if is_dir {
                zip.add_directory(format!("{relative}/"), dir_opts)
                    .map_err(|e| e.to_string())?;
                walk(
                    &path,
                    &relative,
                    rules,
                    zip,
                    file_opts,
                    dir_opts,
                    cancel,
                    lang,
                    excluded,
                    processed_files,
                    processed_bytes,
                    buf,
                    on_progress,
                )?;
            } else if meta.is_file() {
                zip.start_file(&relative, file_opts)
                    .map_err(|e| e.to_string())?;
                let mut input = File::open(&path).map_err(|e| e.to_string())?;
                loop {
                    check_cancel(cancel, lang)?;
                    let n = input.read(buf).map_err(|e| e.to_string())?;
                    if n == 0 {
                        break;
                    }
                    zip.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                    *processed_bytes = processed_bytes.saturating_add(n as u64);
                }
                *processed_files += 1;
                if *processed_files == 1 || *processed_files % 16 == 0 {
                    on_progress(PrepareProgress {
                        stage: PrepareStage::Archiving,
                        processed_files: *processed_files,
                        processed_bytes: *processed_bytes,
                        excluded_count: *excluded,
                    });
                }
            }
        }
        Ok(())
    }

    walk(
        source,
        "",
        rules,
        &mut zip,
        file_opts,
        dir_opts,
        cancel,
        lang,
        &mut excluded,
        &mut processed_files,
        &mut processed_bytes,
        &mut buf,
        on_progress,
    )?;

    on_progress(PrepareProgress {
        stage: PrepareStage::Archiving,
        processed_files,
        processed_bytes,
        excluded_count: excluded,
    });

    let mut writer = zip.finish().map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    drop(writer);
    let size = fs::metadata(destination)
        .map_err(|e| e.to_string())?
        .len();
    let hash = compute_file_md5(destination, cancel, lang)?;
    Ok((hash, size, excluded))
}

fn stream_files_to_zip_with_md5<F>(
    members: &[PathBuf],
    destination: &Path,
    compression_level: Option<i64>,
    cancel: &AtomicBool,
    lang: Language,
    on_progress: &mut F,
) -> Result<(String, u64, usize), String>
where
    F: FnMut(PrepareProgress),
{
    let file = File::options()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|e| e.to_string())?;
    let mut zip = ZipWriter::new(BufWriter::with_capacity(256 * 1024, file));
    let file_opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(compression_level);
    let mut buf = vec![0u8; 256 * 1024];
    let mut processed_bytes = 0u64;

    for (idx, path) in members.iter().enumerate() {
        check_cancel(cancel, lang)?;
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| tr_fmt(lang, "err.invalid_name", &[&path.display().to_string()]))?;
        zip.start_file(name, file_opts).map_err(|e| e.to_string())?;
        let mut input = File::open(path).map_err(|e| e.to_string())?;
        loop {
            check_cancel(cancel, lang)?;
            let n = input.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            zip.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            processed_bytes = processed_bytes.saturating_add(n as u64);
        }
        on_progress(PrepareProgress {
            stage: PrepareStage::Archiving,
            processed_files: idx + 1,
            processed_bytes,
            excluded_count: 0,
        });
    }

    let mut writer = zip.finish().map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    drop(writer);
    let size = fs::metadata(destination)
        .map_err(|e| e.to_string())?
        .len();
    let hash = compute_file_md5(destination, cancel, lang)?;
    Ok((hash, size, 0))
}

fn copy_file_with_md5(
    source: &Path,
    destination: &Path,
    cancel: &AtomicBool,
    lang: Language,
) -> Result<(String, u64), String> {
    let mut input = File::open(source).map_err(|e| e.to_string())?;
    let out = File::options()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|e| e.to_string())?;
    let mut writer = Md5Writer::new(BufWriter::with_capacity(256 * 1024, out));
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        check_cancel(cancel, lang)?;
        let n = input.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).map_err(|e| e.to_string())?;
    }
    writer.finish().map_err(|e| e.to_string())
}

pub fn compute_file_md5(path: &Path, cancel: &AtomicBool, lang: Language) -> Result<String, String> {
    let mut input = File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        check_cancel(cancel, lang)?;
        let n = input.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn is_office_file(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|ext| OFFICE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn remove_extension(name: &str) -> String {
    match name.rfind('.') {
        Some(pos) if pos > 0 => name[..pos].to_string(),
        _ => name.to_string(),
    }
}

fn has_decrypt_marker(path: &Path) -> Result<bool, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut header = [0u8; 6];
    let n = file.read(&mut header).map_err(|e| e.to_string())?;
    Ok(n == 6 && &header == b"877D1C")
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn check_cancel(cancel: &AtomicBool, lang: Language) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err(tr(lang, "err.cancelled"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::safe_zip::extract_safe_zip;
    use tempfile::tempdir;

    #[test]
    fn streaming_zip_md5_matches_disk_and_respects_exclusions() {
        let dir = tempdir().unwrap();
        let project = dir.path().join("demo");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::create_dir_all(project.join("projects/cache")).unwrap();
        fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(project.join("中文说明.txt"), "你好，闪传！").unwrap();
        fs::write(project.join("projects/cache/big.bin"), vec![42u8; 4096]).unwrap();

        let mut settings = AppSettings::default();
        settings.directory = "/share".to_string();
        settings.directory_exclusion_rules = "projects/\n".to_string();

        let entry = HistoryEntry::new_files(vec![project.to_string_lossy().to_string()]);
        let cancel = AtomicBool::new(false);
        let prepared = prepare_transfer(
            &entry,
            &settings,
            1_700_000_000_000,
            &cancel,
            Language::ZhHans,
            |_| {},
        )
        .unwrap();

        assert_eq!(prepared.excluded_item_count, 1);
        assert_eq!(prepared.files.len(), 2);

        let archive_upload = &prepared.files[0];
        let control_upload = &prepared.files[1];
        assert_eq!(archive_upload.remote_name, "demo");
        assert_eq!(archive_upload.directory, "/share/system_temp");
        assert_eq!(control_upload.remote_name, "copy.temp.1700000000000");

        let control_text = fs::read_to_string(&control_upload.local_path).unwrap();
        let disk_md5 = compute_file_md5(&archive_upload.local_path, &cancel, Language::ZhHans).unwrap();
        assert_eq!(
            control_text,
            format!("file=folder:demo|{disk_md5}\r\n1700000000000")
        );

        let extract_dir = dir.path().join("extracted");
        extract_safe_zip(&archive_upload.local_path, &extract_dir, &cancel, Language::ZhHans).unwrap();
        assert_eq!(
            fs::read_to_string(extract_dir.join("src/main.rs")).unwrap(),
            "fn main() {}\n"
        );
        assert_eq!(
            fs::read_to_string(extract_dir.join("中文说明.txt")).unwrap(),
            "你好，闪传！"
        );
        assert!(!extract_dir.join("projects").exists());
    }

    #[test]
    fn groups_same_stem_different_extension_files() {
        let dir = tempdir().unwrap();
        let f1 = dir.path().join("report.txt");
        let f2 = dir.path().join("report.json");
        fs::write(&f1, "hello").unwrap();
        fs::write(&f2, "{}").unwrap();

        let settings = AppSettings::default();
        let entry = HistoryEntry::new_files(vec![
            f1.to_string_lossy().to_string(),
            f2.to_string_lossy().to_string(),
        ]);
        let cancel = AtomicBool::new(false);
        let prepared =
            prepare_transfer(&entry, &settings, 12345, &cancel, Language::ZhHans, |_| {}).unwrap();
        assert_eq!(prepared.grouped_file_folders.len(), 1);
        assert_eq!(prepared.files.len(), 2);
        assert!(prepared.files[0].remote_name.starts_with("闪传多格式-12345-"));
    }

    #[test]
    fn routes_marked_office_file_to_decrypt_prefix() {
        let dir = tempdir().unwrap();
        let doc = dir.path().join("secret.docx");
        fs::write(&doc, b"877D1Cpayload").unwrap();

        let mut settings = AppSettings::default();
        settings.directory = "/team/inbox".to_string();
        settings.decrypt_prefix = "/jiemi/".to_string();
        settings.auto_decrypt = true;

        let entry = HistoryEntry::new_files(vec![doc.to_string_lossy().to_string()]);
        let cancel = AtomicBool::new(false);
        let prepared =
            prepare_transfer(&entry, &settings, 999, &cancel, Language::ZhHans, |_| {}).unwrap();
        assert_eq!(prepared.files[0].directory, "/jiemi/inbox");
        assert_eq!(prepared.files[0].remote_name, "secret.docx");
        let control = fs::read_to_string(&prepared.files[1].local_path).unwrap();
        assert!(control.starts_with("file=877D1C:secret.docx|"));
    }
}
