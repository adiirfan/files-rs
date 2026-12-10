//! Local filesystem backend (Internal Storage, SD Card, USB OTG), Google Files
//! parity category scanner, Trash with restore, and pure-Rust ZIP archives.

use std::collections::{HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use files_core::model::{Category, CategoryStats, Entry, EntryKind};
use serde::{Deserialize, Serialize};

use crate::{STREAM_BUF, VfsBackend, VfsError, VfsResult};

pub struct LocalBackend {
    pub root: String,
}

impl LocalBackend {
    pub fn new(root: String) -> LocalBackend {
        LocalBackend { root }
    }

    fn resolve(&self, path: &str) -> PathBuf {
        if path.is_empty() || path == "/" {
            PathBuf::from(&self.root)
        } else {
            PathBuf::from(path)
        }
    }
}

fn entry_from_path(path: &Path) -> Option<Entry> {
    let meta = fs::metadata(path).ok()?;
    let name = path.file_name()?.to_string_lossy().into_owned();
    let is_dir = meta.is_dir();
    let size = if is_dir { 0 } else { meta.len() };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64);
    Some(Entry::new(name, path.to_string_lossy().into_owned(), is_dir, size, modified))
}

impl VfsBackend for LocalBackend {
    fn list(&mut self, path: &str) -> VfsResult<Vec<Entry>> {
        let dir = self.resolve(path);
        let mut out = Vec::new();
        for item in fs::read_dir(&dir)? {
            let Ok(item) = item else { continue };
            let p = item.path();
            if let Some(entry) = entry_from_path(&p) {
                out.push(entry);
            }
        }
        Ok(out)
    }

    fn mkdir(&mut self, path: &str) -> VfsResult<()> {
        fs::create_dir_all(self.resolve(path))?;
        Ok(())
    }

    fn delete(&mut self, path: &str, is_dir: bool) -> VfsResult<()> {
        let p = self.resolve(path);
        if is_dir || p.is_dir() {
            fs::remove_dir_all(&p)?;
        } else {
            fs::remove_file(&p)?;
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> VfsResult<()> {
        fs::rename(self.resolve(from), self.resolve(to))?;
        Ok(())
    }

    fn read_stream(&mut self, path: &str) -> VfsResult<(Box<dyn Read + Send>, u64)> {
        let p = self.resolve(path);
        let file = File::open(&p)?;
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok((Box::new(BufReader::with_capacity(STREAM_BUF, file)), len))
    }

    fn write_stream(&mut self, path: &str, reader: &mut dyn Read, _size_hint: Option<u64>) -> VfsResult<u64> {
        let p = self.resolve(path);
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = File::create(&p)?;
        let mut writer = BufWriter::with_capacity(STREAM_BUF, file);
        let mut buf = vec![0u8; STREAM_BUF];
        let mut total = 0u64;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
            total += n as u64;
        }
        writer.flush()?;
        Ok(total)
    }
}

/// Trash support: moves deleted files to `<root>/.files-rs-trash` with metadata so they can be restored.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrashRecord {
    pub trash_name: String,
    pub original_path: String,
    pub deleted_at: i64,
    pub is_dir: bool,
}

fn trash_dir(root: &str) -> PathBuf {
    Path::new(root).join(".files-rs-trash")
}

fn trash_index_path(root: &str) -> PathBuf {
    trash_dir(root).join("index.json")
}

pub fn load_trash_index(root: &str) -> Vec<TrashRecord> {
    fs::read_to_string(trash_index_path(root))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_trash_index(root: &str, records: &[TrashRecord]) -> VfsResult<()> {
    let dir = trash_dir(root);
    fs::create_dir_all(&dir)?;
    let json = serde_json::to_string_pretty(records).map_err(|e| VfsError::Protocol(e.to_string()))?;
    fs::write(trash_index_path(root), json)?;
    Ok(())
}

pub fn move_to_trash(root: &str, item: &Entry) -> VfsResult<()> {
    let dir = trash_dir(root);
    fs::create_dir_all(&dir)?;
    let now = chrono::Utc::now().timestamp();
    let trash_name = format!("{now}_{}", item.name);
    let dest = dir.join(&trash_name);
    if fs::rename(&item.path, &dest).is_err() {
        // Cross-device fallback
        let mut backend = LocalBackend::new(root.to_string());
        if item.is_dir {
            copy_dir_local(Path::new(&item.path), &dest)?;
            fs::remove_dir_all(&item.path)?;
        } else {
            let (mut r, _) = backend.read_stream(&item.path)?;
            backend.write_stream(&dest.to_string_lossy(), &mut r, Some(item.size))?;
            fs::remove_file(&item.path)?;
        }
    }
    let mut index = load_trash_index(root);
    index.push(TrashRecord {
        trash_name,
        original_path: item.path.clone(),
        deleted_at: now,
        is_dir: item.is_dir,
    });
    save_trash_index(root, &index)
}

pub fn list_trash(root: &str) -> Vec<Entry> {
    let dir = trash_dir(root);
    let mut out = Vec::new();
    for rec in load_trash_index(root) {
        let p = dir.join(&rec.trash_name);
        if let Some(mut e) = entry_from_path(&p) {
            if let Some(orig_name) = Path::new(&rec.original_path).file_name() {
                e.name = orig_name.to_string_lossy().into_owned();
            }
            e.mime = format!("From {}", rec.original_path);
            out.push(e);
        }
    }
    out
}

pub fn restore_from_trash(root: &str, trash_path: &str) -> VfsResult<()> {
    let mut index = load_trash_index(root);
    let trash_name = Path::new(trash_path).file_name().and_then(|s| s.to_str()).unwrap_or("");
    if let Some(pos) = index.iter().position(|r| r.trash_name == trash_name) {
        let rec = index.remove(pos);
        if let Some(parent) = Path::new(&rec.original_path).parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::rename(trash_path, &rec.original_path)?;
        save_trash_index(root, &index)?;
    }
    Ok(())
}

pub fn empty_trash(root: &str) -> VfsResult<()> {
    let dir = trash_dir(root);
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    Ok(())
}

fn copy_dir_local(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let p = entry.path();
        let target = dst.join(entry.file_name());
        if p.is_dir() {
            copy_dir_local(&p, &target)?;
        } else {
            fs::copy(&p, &target)?;
        }
    }
    Ok(())
}

/// Fast BFS local directory walker skipping protected/hidden system trees for Google Files parity categories.
fn walk_local_files_filtered(
    roots: &[String],
    max_files: usize,
    mut name_filter: impl FnMut(&str) -> bool,
    mut visit: impl FnMut(&Entry),
) {
    let mut queue: VecDeque<(PathBuf, usize)> = roots.iter().map(|r| (PathBuf::from(r), 0)).collect();
    let mut seen = 0usize;
    while let Some((dir, depth)) = queue.pop_front() {
        if depth > 8 || seen >= max_files {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for item in rd.flatten() {
            let p = item.path();
            let Some(fname) = p.file_name().and_then(|s| s.to_str()) else { continue };
            if fname.starts_with('.') || fname == "Android" {
                continue;
            }
            let Ok(ft) = item.file_type() else { continue };
            if ft.is_dir() {
                queue.push_back((p, depth + 1));
            } else if ft.is_file() {
                seen += 1;
                if name_filter(fname)
                    && let Some(e) = entry_from_path(&p)
                {
                    visit(&e);
                }
                if seen >= max_files {
                    break;
                }
            }
        }
    }
}

fn walk_local_files(roots: &[String], max_files: usize, visit: impl FnMut(&Entry)) {
    walk_local_files_filtered(roots, max_files, |_| true, visit);
}

pub fn scan_category(roots: &[String], cat: Category, favorites: &HashSet<String>) -> Vec<Entry> {
    if cat == Category::Downloads {
        let mut out = Vec::new();
        for r in roots {
            for sub in ["Download", "Downloads"] {
                let d = Path::new(r).join(sub);
                if let Ok(rd) = fs::read_dir(&d) {
                    for item in rd.flatten() {
                        if let Some(e) = entry_from_path(&item.path()) {
                            out.push(e);
                        }
                    }
                }
            }
        }
        return out;
    }
    if cat == Category::Favorites {
        return favorites.iter().filter_map(|p| entry_from_path(Path::new(p))).collect();
    }
    let mut out = Vec::new();
    walk_local_files_filtered(
        roots,
        100_000,
        |fname| match cat {
            Category::Images => EntryKind::from_name(fname, false) == EntryKind::Image,
            Category::Videos => EntryKind::from_name(fname, false) == EntryKind::Video,
            Category::Audio => EntryKind::from_name(fname, false) == EntryKind::Audio,
            Category::Documents => EntryKind::from_name(fname, false) == EntryKind::Document,
            Category::Apps => EntryKind::from_name(fname, false) == EntryKind::Apk,
            Category::Archives => EntryKind::from_name(fname, false) == EntryKind::Archive,
            Category::Recent | Category::LargeFiles => true,
            Category::Downloads | Category::Favorites => false,
        },
        |e| {
            let matched = match cat {
                Category::Images => e.kind == EntryKind::Image,
                Category::Videos => e.kind == EntryKind::Video,
                Category::Audio => e.kind == EntryKind::Audio,
                Category::Documents => e.kind == EntryKind::Document,
                Category::Apps => e.kind == EntryKind::Apk,
                Category::Archives => e.kind == EntryKind::Archive,
                Category::Recent => true,
                Category::LargeFiles => e.size >= 20 * 1024 * 1024,
                Category::Downloads | Category::Favorites => false,
            };
            if matched {
                out.push(e.clone());
            }
        },
    );
    if cat == Category::Recent {
        out.sort_by(|a, b| b.modified.cmp(&a.modified));
        out.truncate(80);
    } else if cat == Category::LargeFiles {
        out.sort_by(|a, b| b.size.cmp(&a.size));
        out.truncate(100);
    }
    out
}

pub fn scan_stats(roots: &[String], favorites: &HashSet<String>) -> (CategoryStats, Vec<Entry>) {
    let mut counts = [
        (Category::Downloads, 0usize, 0u64),
        (Category::Images, 0, 0),
        (Category::Videos, 0, 0),
        (Category::Audio, 0, 0),
        (Category::Documents, 0, 0),
        (Category::Apps, 0, 0),
        (Category::Archives, 0, 0),
        (Category::Favorites, favorites.len(), 0),
    ];
    let mut large = 0usize;
    let mut recent: Vec<Entry> = Vec::new();

    // Downloads quick count
    for r in roots {
        for sub in ["Download", "Downloads"] {
            if let Ok(rd) = fs::read_dir(Path::new(r).join(sub)) {
                for item in rd.flatten() {
                    if let Some(e) = entry_from_path(&item.path()) {
                        counts[0].1 += 1;
                        counts[0].2 += e.size;
                    }
                }
            }
        }
    }

    walk_local_files(roots, 100_000, |e| {
        let idx = match e.kind {
            EntryKind::Image => Some(1),
            EntryKind::Video => Some(2),
            EntryKind::Audio => Some(3),
            EntryKind::Document => Some(4),
            EntryKind::Apk => Some(5),
            EntryKind::Archive => Some(6),
            _ => None,
        };
        if let Some(i) = idx {
            counts[i].1 += 1;
            counts[i].2 += e.size;
        }
        if e.size >= 20 * 1024 * 1024 {
            large += 1;
        }
        if recent.len() < 40 {
            recent.push(e.clone());
        } else if let Some((min_i, min_e)) = recent.iter().enumerate().min_by_key(|(_, x)| x.modified) {
            if e.modified > min_e.modified {
                recent[min_i] = e.clone();
            }
        }
    });
    recent.sort_by(|a, b| b.modified.cmp(&a.modified));
    recent.truncate(12);
    (CategoryStats { counts, total_large: large }, recent)
}

/// Pure-Rust ZIP archive inspection (browse inside .zip without extracting).
pub fn list_zip(zip_path: &str) -> VfsResult<Vec<Entry>> {
    let file = File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(BufReader::new(file)).map_err(|e| VfsError::Protocol(format!("ZIP: {e}")))?;
    let mut out = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let Ok(entry) = archive.by_index(i) else { continue };
        let name = entry.name().trim_end_matches('/').to_string();
        if name.is_empty() {
            continue;
        }
        let is_dir = entry.is_dir();
        out.push(Entry::new(name.clone(), format!("{zip_path}!/{name}"), is_dir, entry.size(), 0));
    }
    Ok(out)
}

/// Pure-Rust ZIP extraction to `<dest_dir>` with Zip-Slip path sanitization.
pub fn extract_zip(zip_path: &str, dest_dir: &str) -> VfsResult<usize> {
    let file = File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(BufReader::new(file)).map_err(|e| VfsError::Protocol(format!("ZIP: {e}")))?;
    let base = Path::new(dest_dir);
    fs::create_dir_all(base)?;
    let mut count = 0usize;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| VfsError::Protocol(format!("ZIP: {e}")))?;
        let Some(rel) = entry.enclosed_name() else { continue };
        let out_path = base.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out = BufWriter::with_capacity(STREAM_BUF, File::create(&out_path)?);
            io::copy(&mut entry, &mut out)?;
            count += 1;
        }
    }
    Ok(count)
}

fn is_already_compressed(name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    matches!(
        ext.as_deref(),
        Some(
            "mp4" | "mkv" | "webm" | "mov" | "m4v" | "jpg" | "jpeg" | "png" | "webp" | "gif"
                | "heic" | "avif" | "mp3" | "aac" | "m4a" | "ogg" | "opus" | "flac" | "zip"
                | "rar" | "7z" | "gz" | "tgz" | "xz" | "zst" | "bz2" | "apk"
        )
    )
}

/// Pure-Rust streaming ZIP compression for one or more local files/folders.
pub fn compress_zip(
    items: &[Entry],
    dest_zip: &str,
    cancel: &std::sync::atomic::AtomicBool,
    mut on_progress: impl FnMut(crate::TransferProgress),
) -> VfsResult<usize> {
    use std::sync::atomic::Ordering;
    use zip::write::SimpleFileOptions;

    let mut work: Vec<(PathBuf, String, u64, bool)> = Vec::new();
    for it in items {
        let root = PathBuf::from(&it.path);
        if it.is_dir {
            collect_zip_tree(&root, &it.name, &mut work)?;
        } else if root.is_file() {
            work.push((root, it.name.clone(), it.size, false));
        }
    }
    if work.is_empty() {
        return Err(VfsError::Protocol("No files to compress".into()));
    }

    let total_bytes: u64 = work.iter().map(|w| w.2).sum();
    let total_items = work.len();
    let dst = PathBuf::from(dest_zip);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dst.with_extension("zip.tmp");

    let res = (|| -> VfsResult<usize> {
        let file = File::create(&tmp)?;
        let mut zw = zip::ZipWriter::new(BufWriter::with_capacity(STREAM_BUF, file));
        let mut done_bytes = 0u64;
        let mut file_count = 0usize;
        let mut buf = vec![0u8; STREAM_BUF];

        for (idx, (src_path, rel_name, _sz, is_dir)) in work.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err(VfsError::Cancelled);
            }
            if *is_dir {
                let dir_name = if rel_name.ends_with('/') { rel_name.clone() } else { format!("{rel_name}/") };
                zw.add_directory(&dir_name, SimpleFileOptions::default())
                    .map_err(|e| VfsError::Protocol(format!("ZIP dir: {e}")))?;
                continue;
            }
            let method = if is_already_compressed(rel_name) {
                zip::CompressionMethod::Stored
            } else {
                zip::CompressionMethod::Deflated
            };
            let opts = SimpleFileOptions::default().compression_method(method);
            zw.start_file(rel_name, opts)
                .map_err(|e| VfsError::Protocol(format!("ZIP file: {e}")))?;
            let mut src = File::open(src_path)?;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err(VfsError::Cancelled);
                }
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                zw.write_all(&buf[..n])?;
                done_bytes += n as u64;
                on_progress(crate::TransferProgress {
                    label: format!("Zipping {rel_name}"),
                    done_bytes,
                    total_bytes,
                    done_items: idx,
                    total_items,
                });
            }
            file_count += 1;
        }
        zw.finish().map_err(|e| VfsError::Protocol(format!("ZIP finish: {e}")))?;
        Ok(file_count)
    })();

    match res {
        Ok(n) => {
            fs::rename(&tmp, &dst)?;
            Ok(n)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn collect_zip_tree(dir: &Path, prefix: &str, out: &mut Vec<(PathBuf, String, u64, bool)>) -> io::Result<()> {
    out.push((dir.to_path_buf(), prefix.to_string(), 0, true));
    for item in fs::read_dir(dir)? {
        let item = item?;
        let p = item.path();
        let name = item.file_name().to_string_lossy().into_owned();
        let rel = format!("{prefix}/{name}");
        let ft = item.file_type()?;
        if ft.is_dir() {
            collect_zip_tree(&p, &rel, out)?;
        } else if ft.is_file() {
            let sz = item.metadata().map_or(0, |m| m.len());
            out.push((p, rel, sz, false));
        }
    }
    Ok(())
}

/// Sanitize an archive relative path to block Zip-Slip / RAR path traversal (`..`, absolute paths).
fn safe_archive_rel(p: &Path) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            std::path::Component::Normal(seg) => clean.push(seg),
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    if clean.as_os_str().is_empty() { None } else { Some(clean) }
}

/// RAR4 / RAR5 archive inspection (browse inside `.rar` without extracting).
pub fn list_rar(rar_path: &str) -> VfsResult<Vec<Entry>> {
    let archive = unrar::Archive::new(rar_path)
        .open_for_listing()
        .map_err(|e| VfsError::Protocol(format!("RAR open: {e}")))?;
    let mut out = Vec::new();
    for item in archive {
        let header = item.map_err(|e| VfsError::Protocol(format!("RAR entry: {e}")))?;
        let name = header.filename.to_string_lossy().replace('\\', "/");
        let name = name.trim_matches('/').to_string();
        if name.is_empty() {
            continue;
        }
        out.push(Entry::new(
            name.clone(),
            format!("{rar_path}!/{name}"),
            header.is_directory(),
            header.unpacked_size,
            0,
        ));
    }
    Ok(out)
}

/// RAR4 / RAR5 extraction to `<dest_dir>` with path-traversal protection.
pub fn extract_rar(rar_path: &str, dest_dir: &str) -> VfsResult<usize> {
    let base = Path::new(dest_dir);
    fs::create_dir_all(base)?;
    let mut archive = unrar::Archive::new(rar_path)
        .open_for_processing()
        .map_err(|e| VfsError::Protocol(format!("RAR open: {e}")))?;
    let mut count = 0usize;
    while let Some(header) = archive
        .read_header()
        .map_err(|e| VfsError::Protocol(format!("RAR header: {e}")))?
    {
        let entry = header.entry();
        let norm_str = entry.filename.to_string_lossy().replace('\\', "/");
        let rel_opt = safe_archive_rel(Path::new(&norm_str));
        let is_dir = entry.is_directory();
        archive = if let Some(rel) = rel_opt {
            let out_path = base.join(rel);
            if is_dir {
                fs::create_dir_all(&out_path)?;
                header.skip().map_err(|e| VfsError::Protocol(format!("RAR skip: {e}")))?
            } else {
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                count += 1;
                header
                    .extract_to(&out_path)
                    .map_err(|e| VfsError::Protocol(format!("RAR extract: {e}")))?
            }
        } else {
            header.skip().map_err(|e| VfsError::Protocol(format!("RAR skip: {e}")))?
        };
    }
    Ok(count)
}

pub fn is_supported_archive(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.ends_with(".zip") || low.ends_with(".rar")
}

pub fn list_archive(path: &str) -> VfsResult<Vec<Entry>> {
    if path.to_ascii_lowercase().ends_with(".rar") {
        list_rar(path)
    } else {
        list_zip(path)
    }
}

pub fn extract_archive(path: &str, dest_dir: &str) -> VfsResult<usize> {
    if path.to_ascii_lowercase().ends_with(".rar") {
        extract_rar(path, dest_dir)
    } else {
        extract_zip(path, dest_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_backend_crud_and_trash() {
        let tmp = std::env::temp_dir().join(format!("files_rs_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let root = tmp.to_string_lossy().into_owned();
        let mut b = LocalBackend::new(root.clone());

        let dir_path = tmp.join("Docs").to_string_lossy().into_owned();
        b.mkdir(&dir_path).unwrap();
        let file_path = tmp.join("Docs/hello.txt").to_string_lossy().into_owned();
        let mut cursor = io::Cursor::new(b"holo files-rs");
        b.write_stream(&file_path, &mut cursor, Some(13)).unwrap();

        let entries = b.list(&dir_path).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "hello.txt");

        move_to_trash(&root, &entries[0]).unwrap();
        assert!(b.list(&dir_path).unwrap().is_empty());
        let trashed = list_trash(&root);
        assert_eq!(trashed.len(), 1);
        restore_from_trash(&root, &trashed[0].path).unwrap();
        assert_eq!(b.list(&dir_path).unwrap().len(), 1);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn compress_and_extract_zip_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("files_rs_zip_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("album/sub")).unwrap();
        fs::write(tmp.join("album/hello.txt"), b"hello zip world").unwrap();
        fs::write(tmp.join("album/sub/data.bin"), vec![0x42u8; 4096]).unwrap();

        let dir_entry = entry_from_path(&tmp.join("album")).unwrap();
        let zip_path = tmp.join("album.zip").to_string_lossy().into_owned();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let n = compress_zip(&[dir_entry], &zip_path, &cancel, |_| {}).unwrap();
        assert_eq!(n, 2);

        let listed = list_archive(&zip_path).unwrap();
        assert!(listed.iter().any(|e| e.name.ends_with("hello.txt")));
        assert!(listed.iter().any(|e| e.name.ends_with("data.bin")));

        let out_dir = tmp.join("extracted").to_string_lossy().into_owned();
        let extracted = extract_archive(&zip_path, &out_dir).unwrap();
        assert_eq!(extracted, 2);
        assert_eq!(fs::read(tmp.join("extracted/album/hello.txt")).unwrap(), b"hello zip world");
        assert_eq!(fs::read(tmp.join("extracted/album/sub/data.bin")).unwrap(), vec![0x42u8; 4096]);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bfs_walker_visits_shallow_siblings_first_and_sees_new_files() {
        let tmp = std::env::temp_dir().join(format!("files_rs_bfs_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("Alpha/sub1/sub2")).unwrap();
        fs::create_dir_all(tmp.join("Pictures")).unwrap();
        for i in 0..10 {
            fs::write(tmp.join(format!("Alpha/sub1/sub2/deep_{i}.txt")), b"x").unwrap();
        }
        fs::write(tmp.join("Pictures/photo1.jpg"), b"img").unwrap();

        let roots = vec![tmp.to_string_lossy().into_owned()];
        // With a tiny cap of 3, BFS visits depth-1 files (Pictures/photo1.jpg) before depth-3 files.
        let mut shallow = Vec::new();
        walk_local_files(&roots, 3, |e| shallow.push(e.name.clone()));
        assert!(shallow.iter().any(|n| n == "photo1.jpg"), "expected shallow sibling first, got {shallow:?}");

        // Adding a new file after an initial scan is picked up on the next category scan.
        fs::write(tmp.join("Pictures/photo2.png"), b"img2").unwrap();
        let imgs = scan_category(&roots, Category::Images, &HashSet::new());
        let names: HashSet<String> = imgs.into_iter().map(|e| e.name).collect();
        assert!(names.contains("photo1.jpg"));
        assert!(names.contains("photo2.png"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
