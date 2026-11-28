//! Pure-Rust Virtual File System supporting local Android storage (with
//! Google Files parity categories, Trash, and ZIP), LAN shares (SMB2/3, SFTP,
//! WebDAV, FTP/FTPS), and Cloud Drives (Google Drive, OneDrive, Dropbox, S3).

pub mod cloud;
pub mod ftp;
pub mod local;
pub mod sftp;
pub mod smb;
pub mod webdav;

use std::fmt;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use files_core::browser::join_path;
use files_core::model::{BackendId, ConnectionConfig, Entry, Protocol, TransferProgress};

/// 256 KB streaming transfer buffer: high throughput over LAN/cloud with tiny RAM footprint.
pub const STREAM_BUF: usize = 256 * 1024;

#[derive(Debug)]
pub enum VfsError {
    Io(io::Error),
    Auth(String),
    NotFound(String),
    Protocol(String),
    Cancelled,
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VfsError::Io(e) => write!(f, "{e}"),
            VfsError::Auth(m) => write!(f, "Auth failed: {m}"),
            VfsError::NotFound(m) => write!(f, "Not found: {m}"),
            VfsError::Protocol(m) => write!(f, "{m}"),
            VfsError::Cancelled => write!(f, "Cancelled"),
        }
    }
}

impl std::error::Error for VfsError {}

impl From<io::Error> for VfsError {
    fn from(e: io::Error) -> VfsError {
        if e.kind() == io::ErrorKind::NotFound {
            VfsError::NotFound(e.to_string())
        } else {
            VfsError::Io(e)
        }
    }
}

pub type VfsResult<T> = Result<T, VfsError>;

/// Unified synchronous-streaming backend trait run on background worker threads.
pub trait VfsBackend: Send {
    fn list(&mut self, path: &str) -> VfsResult<Vec<Entry>>;
    fn mkdir(&mut self, path: &str) -> VfsResult<()>;
    fn delete(&mut self, path: &str, is_dir: bool) -> VfsResult<()>;
    fn rename(&mut self, from: &str, to: &str) -> VfsResult<()>;
    fn read_stream(&mut self, path: &str) -> VfsResult<(Box<dyn Read + Send>, u64)>;
    fn write_stream(&mut self, path: &str, reader: &mut dyn Read, size_hint: Option<u64>) -> VfsResult<u64>;
}

/// Build the concrete pure-Rust backend for a `BackendId`.
pub fn open_backend(id: &BackendId, connections: &[ConnectionConfig]) -> VfsResult<Box<dyn VfsBackend>> {
    match id {
        BackendId::Local(root) => Ok(Box::new(local::LocalBackend::new(root.clone()))),
        BackendId::Remote(conn_id) => {
            let cfg = connections
                .iter()
                .find(|c| c.id == *conn_id)
                .ok_or_else(|| VfsError::NotFound(format!("Connection {conn_id} not found")))?;
            open_connection(cfg)
        }
    }
}

pub fn open_connection(cfg: &ConnectionConfig) -> VfsResult<Box<dyn VfsBackend>> {
    match cfg.protocol {
        Protocol::Smb => Ok(Box::new(smb::SmbBackend::new(cfg.clone()))),
        Protocol::Sftp => Ok(Box::new(sftp::SftpBackend::new(cfg.clone()))),
        Protocol::WebDav => Ok(Box::new(webdav::WebDavBackend::new(cfg.clone()))),
        Protocol::Ftp => Ok(Box::new(ftp::FtpBackend::new(cfg.clone()))),
        Protocol::GoogleDrive => Ok(Box::new(cloud::GoogleDriveBackend::new(cfg.clone()))),
        Protocol::OneDrive => Ok(Box::new(cloud::OneDriveBackend::new(cfg.clone()))),
        Protocol::Dropbox => Ok(Box::new(cloud::DropboxBackend::new(cfg.clone()))),
        Protocol::S3 => Ok(Box::new(cloud::S3Backend::new(cfg.clone()))),
    }
}

/// Load saved network share & cloud connections from `<data_dir>/connections.json`.
pub fn load_connections(data_dir: &Path) -> Vec<ConnectionConfig> {
    let path = data_dir.join("connections.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// Save network share & cloud connections atomically.
pub fn save_connections(data_dir: &Path, conns: &[ConnectionConfig]) -> io::Result<()> {
    let path = data_dir.join("connections.json");
    let tmp = path.with_extension("tmp");
    let json = serde_json::to_string_pretty(conns).map_err(io::Error::other)?;
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, &path)
}

/// Reader wrapper that tracks streamed bytes and checks cancellation on every chunk.
struct ProgressReader<'a> {
    inner: Box<dyn Read + Send>,
    done: u64,
    cancel: &'a AtomicBool,
    on_bytes: &'a mut dyn FnMut(u64),
}

impl Read for ProgressReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.done += n as u64;
            (self.on_bytes)(n as u64);
        }
        Ok(n)
    }
}

/// Stream-copy or move `items` across ANY combination of Local, LAN Share, and Cloud Drive backends.
#[allow(clippy::too_many_arguments)]
pub fn transfer_items(
    src_id: &BackendId,
    dst_id: &BackendId,
    dst_dir: &str,
    items: &[Entry],
    delete_source: bool,
    connections: &[ConnectionConfig],
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(TransferProgress),
) -> VfsResult<()> {
    let total_bytes: u64 = items.iter().map(|i| i.size).sum();
    let total_items = items.len();
    let mut done_bytes = 0u64;

    // Fast path: same local filesystem move via atomic rename.
    if delete_source && matches!((src_id, dst_id), (BackendId::Local(_), BackendId::Local(_))) {
        let mut backend = open_backend(dst_id, connections)?;
        for (idx, item) in items.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err(VfsError::Cancelled);
            }
            let dest_path = join_path(dst_dir, &item.name);
            on_progress(TransferProgress {
                label: format!("Moving {}", item.name),
                done_bytes,
                total_bytes,
                done_items: idx,
                total_items,
            });
            if backend.rename(&item.path, &dest_path).is_ok() {
                done_bytes += item.size;
                continue;
            }
            // Fall through to stream copy + delete if across mount points.
            let mut src = open_backend(src_id, connections)?;
            copy_entry_recursive(&mut *src, &mut *backend, item, &dest_path, cancel, &mut |n| {
                done_bytes += n;
                on_progress(TransferProgress {
                    label: format!("Moving {}", item.name),
                    done_bytes,
                    total_bytes,
                    done_items: idx,
                    total_items,
                });
            })?;
            src.delete(&item.path, item.is_dir)?;
        }
        return Ok(());
    }

    let mut src = open_backend(src_id, connections)?;
    let mut dst = open_backend(dst_id, connections)?;

    for (idx, item) in items.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(VfsError::Cancelled);
        }
        let dest_path = join_path(dst_dir, &item.name);
        let verb = if delete_source { "Moving" } else { "Copying" };
        on_progress(TransferProgress {
            label: format!("{verb} {}", item.name),
            done_bytes,
            total_bytes,
            done_items: idx,
            total_items,
        });
        copy_entry_recursive(&mut *src, &mut *dst, item, &dest_path, cancel, &mut |n| {
            done_bytes += n;
            on_progress(TransferProgress {
                label: format!("{verb} {}", item.name),
                done_bytes,
                total_bytes,
                done_items: idx,
                total_items,
            });
        })?;
        if delete_source {
            src.delete(&item.path, item.is_dir)?;
        }
    }
    Ok(())
}

fn copy_entry_recursive(
    src: &mut dyn VfsBackend,
    dst: &mut dyn VfsBackend,
    entry: &Entry,
    dest_path: &str,
    cancel: &AtomicBool,
    on_bytes: &mut dyn FnMut(u64),
) -> VfsResult<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(VfsError::Cancelled);
    }
    if entry.is_dir {
        let _ = dst.mkdir(dest_path);
        for child in src.list(&entry.path)? {
            let child_dest = join_path(dest_path, &child.name);
            copy_entry_recursive(src, dst, &child, &child_dest, cancel, on_bytes)?;
        }
        return Ok(());
    }
    let (reader, size) = src.read_stream(&entry.path)?;
    let mut pr = ProgressReader { inner: reader, done: 0, cancel, on_bytes };
    dst.write_stream(dest_path, &mut pr, if size > 0 { Some(size) } else { Some(entry.size) })?;
    Ok(())
}

/// Shared pooled HTTP agent using pure-Rust `rustls` + Mozilla WebPKI roots.
pub fn http_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(std::time::Duration::from_secs(12)))
        .timeout_global(Some(std::time::Duration::from_secs(120)))
        .http_status_as_error(false)
        .build();
    ureq::Agent::new_with_config(config)
}
