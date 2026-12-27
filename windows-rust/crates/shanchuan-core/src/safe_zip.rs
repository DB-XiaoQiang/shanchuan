use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use zip::ZipArchive;

use crate::i18n::{tr, tr_fmt, Language};

/// Safely extracts a ZIP archive into `destination`, rejecting absolute paths,
/// path traversal, symlinks, duplicate paths, and Windows-unsafe filenames.
pub fn extract_safe_zip(
    archive_path: &Path,
    destination: &Path,
    cancel: &AtomicBool,
    lang: Language,
) -> Result<(), String> {
    extract_safe_zip_with_progress(archive_path, destination, cancel, lang, |_, _, _, _| {})
}

/// Safely extracts a ZIP archive with per-chunk cancellation checks and progress callbacks:
/// `(extracted_files, total_files, extracted_bytes, total_uncompressed_bytes)`.
pub fn extract_safe_zip_with_progress<F>(
    archive_path: &Path,
    destination: &Path,
    cancel: &AtomicBool,
    lang: Language,
    mut on_progress: F,
) -> Result<(), String>
where
    F: FnMut(usize, usize, u64, u64),
{
    let file = File::open(archive_path).map_err(|e| e.to_string())?;
    let mut archive = ZipArchive::new(file).map_err(|e| e.to_string())?;

    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut plan: Vec<(usize, String, bool)> = Vec::with_capacity(archive.len());
    let mut total_files: usize = 0;
    let mut total_bytes: u64 = 0;

    for index in 0..archive.len() {
        if cancel.load(Ordering::Relaxed) {
            return Err(tr(lang, "err.cancelled"));
        }
        let entry = archive.by_index(index).map_err(|e| e.to_string())?;
        let raw_name = entry.name().to_string();
        let is_directory = entry.is_dir() || raw_name.ends_with('/') || raw_name.ends_with('\\');

        // Reject Unix symlinks (S_IFLNK = 0o120000) or zip crate's symlink detection.
        if entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|mode| (mode & 0o170000) == 0o120000)
        {
            return Err(tr(lang, "err.zip_symlink"));
        }

        let relative = validate_entry_path(&raw_name, is_directory, lang)?;
        if relative.is_empty() && is_directory {
            continue;
        }
        // Use case-insensitive dedup key to protect Windows filesystems.
        let dedup_key = relative.to_lowercase();
        if !seen_paths.insert(dedup_key) {
            return Err(tr(lang, "err.zip_duplicate"));
        }
        if !is_directory {
            total_files += 1;
            total_bytes = total_bytes.saturating_add(entry.size());
        }
        plan.push((index, relative, is_directory));
    }

    fs::create_dir_all(destination).map_err(|e| e.to_string())?;
    let result = (|| -> Result<(), String> {
        let mut extracted_files: usize = 0;
        let mut extracted_bytes: u64 = 0;
        let mut buf = vec![0u8; 64 * 1024];
        on_progress(0, total_files, 0, total_bytes);

        for (index, relative, is_directory) in plan {
            if cancel.load(Ordering::Relaxed) {
                return Err(tr(lang, "err.cancelled"));
            }
            let target = destination.join(&relative);
            if is_directory {
                fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                continue;
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut entry = archive.by_index(index).map_err(|e| e.to_string())?;
            let mut out = File::options()
                .write(true)
                .create_new(true)
                .open(&target)
                .map_err(|e| e.to_string())?;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err(tr(lang, "err.cancelled"));
                }
                let n = entry.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                extracted_bytes = extracted_bytes.saturating_add(n as u64);
                on_progress(extracted_files, total_files, extracted_bytes, total_bytes);
            }
            extracted_files += 1;
            on_progress(extracted_files, total_files, extracted_bytes, total_bytes);
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(destination);
    }
    result
}

pub fn validate_windows_local_name(name: &str, lang: Language) -> Result<(), String> {
    if name.is_empty()
        || name.ends_with(' ')
        || name.ends_with('.')
        || name.chars().any(char::is_control)
        || name
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        || is_windows_reserved_device(name)
    {
        return Err(tr_fmt(lang, "err.invalid_local_name", &[name]));
    }
    Ok(())
}

fn is_windows_reserved_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("");
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    if upper.len() == 4 {
        let bytes = upper.as_bytes();
        if (upper.starts_with("COM") || upper.starts_with("LPT"))
            && (b'1'..=b'9').contains(&bytes[3])
        {
            return true;
        }
    }
    false
}

fn validate_entry_path(raw: &str, is_directory: bool, lang: Language) -> Result<String, String> {
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(tr(lang, "err.zip_empty_path"));
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(tr(lang, "err.zip_absolute_path"));
    }
    let components: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    if components.is_empty() && !is_directory {
        return Err(tr_fmt(lang, "err.zip_invalid_path", &[raw]));
    }
    for component in &components {
        if *component == "."
            || *component == ".."
            || component.ends_with(' ')
            || component.ends_with('.')
            || component.chars().any(char::is_control)
            || component
                .chars()
                .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
            || is_windows_reserved_device(component)
        {
            return Err(tr_fmt(lang, "err.zip_invalid_path", &[raw]));
        }
    }
    Ok(components.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    #[test]
    fn rejects_traversal_absolute_symlink_and_duplicate() {
        let dir = tempdir().unwrap();
        let cancel = AtomicBool::new(false);

        // Traversal
        let bad_zip = dir.path().join("traversal.zip");
        {
            let mut zw = ZipWriter::new(File::create(&bad_zip).unwrap());
            zw.start_file("../evil.txt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"x").unwrap();
            zw.finish().unwrap();
        }
        assert!(
            extract_safe_zip(&bad_zip, &dir.path().join("out1"), &cancel, Language::ZhHans).is_err()
        );

        // Symlink
        let sym_zip = dir.path().join("symlink.zip");
        {
            let mut zw = ZipWriter::new(File::create(&sym_zip).unwrap());
            zw.add_symlink("link", "/etc/passwd", SimpleFileOptions::default())
                .unwrap();
            zw.finish().unwrap();
        }
        assert!(
            extract_safe_zip(&sym_zip, &dir.path().join("out2"), &cancel, Language::ZhHans).is_err()
        );

        // Case-insensitive duplicate
        let dup_zip = dir.path().join("dup.zip");
        {
            let mut zw = ZipWriter::new(File::create(&dup_zip).unwrap());
            zw.start_file("Readme.txt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"1").unwrap();
            zw.start_file("readme.txt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"2").unwrap();
            zw.finish().unwrap();
        }
        assert!(
            extract_safe_zip(&dup_zip, &dir.path().join("out3"), &cancel, Language::ZhHans).is_err()
        );
    }
}
