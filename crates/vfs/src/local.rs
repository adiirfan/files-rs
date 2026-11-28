//! Local filesystem backend (Internal Storage, SD Card, USB OTG), Google Files
//! parity category scanner, Trash with restore, and pure-Rust ZIP archives.

use std::collections::HashSet;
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

/// Fast local directory walker skipping protected/hidden system trees for Google Files parity categories.
fn walk_local_files(roots: &[String], max_files: usize, mut visit: impl FnMut(&Entry)) {
    let mut stack: Vec<(PathBuf, usize)> = roots.iter().map(|r| (PathBuf::from(r), 0)).collect();
    let mut seen = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if depth > 7 || seen >= max_files {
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
                stack.push((p, depth + 1));
            } else if ft.is_file() {
                if let Some(e) = entry_from_path(&p) {
                    visit(&e);
                    seen += 1;
                    if seen >= max_files {
                        break;
                    }
                }
            }
        }
    }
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
    walk_local_files(roots, 8000, |e| {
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
    });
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

    walk_local_files(roots, 8000, |e| {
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
}
