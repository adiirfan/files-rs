//! Process-wide Private Vault session manager, zero-temp-file HTTP Range streaming server,
//! and JNI pipe streaming helpers for `LocalFileProvider`.

use std::io::Read;
use std::os::fd::FromRawFd;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use files_core::model::{Entry, EntryKind};
use holo_vault::{Vault, VaultEntry, VaultHttpServer, VaultKey, VaultResult};

pub const VAULT_URI_PREFIX: &str = "vault://";

static ACTIVE_VAULT: Mutex<Option<Vault>> = Mutex::new(None);
static HTTP_SERVER: OnceLock<VaultHttpServer> = OnceLock::new();

fn http_server() -> Option<&'static VaultHttpServer> {
    if let Some(s) = HTTP_SERVER.get() {
        return Some(s);
    }
    match VaultHttpServer::start() {
        Ok(s) => {
            let _ = HTTP_SERVER.set(s);
            HTTP_SERVER.get()
        }
        Err(e) => {
            log::error!("VaultHttpServer start failed: {e}");
            None
        }
    }
}

pub fn is_unlocked() -> bool {
    ACTIVE_VAULT.lock().unwrap().is_some()
}

pub fn vault_exists(storage_root: &str) -> bool {
    Vault::exists(Path::new(storage_root))
}

pub fn set_unlocked(vault: Vault) {
    *ACTIVE_VAULT.lock().unwrap() = Some(vault);
}

pub fn master_key_bytes() -> Option<[u8; 32]> {
    ACTIVE_VAULT
        .lock()
        .unwrap()
        .as_ref()
        .map(|v| *v.master_key().as_bytes())
}

pub fn entry_count() -> usize {
    ACTIVE_VAULT.lock().unwrap().as_ref().map_or(0, Vault::entry_count)
}

pub fn lock() {
    // Drop Vault -> ZeroizeOnDrop wipes the 256-bit Master Key from RAM immediately.
    *ACTIVE_VAULT.lock().unwrap() = None;
    if let Some(srv) = HTTP_SERVER.get() {
        srv.revoke_all();
    }
}

pub fn with_vault<R>(f: impl FnOnce(&mut Vault) -> R) -> Option<R> {
    let mut guard = ACTIVE_VAULT.lock().unwrap();
    guard.as_mut().map(f)
}

pub fn strip_vault_id(path: &str) -> Option<&str> {
    path.strip_prefix(VAULT_URI_PREFIX)
}

pub fn entry_from_vault(ve: &VaultEntry) -> Entry {
    let kind = EntryKind::from_name(&ve.name, ve.is_dir);
    Entry {
        name: ve.name.clone(),
        path: format!("{VAULT_URI_PREFIX}{}", ve.id),
        is_dir: ve.is_dir,
        kind,
        size: ve.size,
        modified: ve.modified,
        hidden: false,
        mime: ve.mime.clone(),
    }
}

pub fn list_dir_entries(virtual_dir: &str) -> VaultResult<Vec<Entry>> {
    let mut guard = ACTIVE_VAULT.lock().unwrap();
    let Some(v) = guard.as_mut() else {
        return Err(holo_vault::VaultError::NotInitialized);
    };
    let _ = v.reload_index();
    let items = v.list_dir(virtual_dir);
    Ok(items.iter().map(entry_from_vault).collect())
}

pub fn virtual_path_for_id(id: &str) -> Option<String> {
    let guard = ACTIVE_VAULT.lock().unwrap();
    guard.as_ref()?.get_entry(id).map(VaultEntry::virtual_path)
}

pub fn register_http_stream(id: &str) -> Option<(String, String)> {
    let (blob_path, key, name, mime) = {
        let guard = ACTIVE_VAULT.lock().unwrap();
        let v = guard.as_ref()?;
        let e = v.get_entry(id)?;
        if e.is_dir {
            return None;
        }
        (v.blob_path(id), v.master_key(), e.name.clone(), e.mime.clone())
    };
    let srv = http_server()?;
    let url = srv.register(blob_path, key, &name, &mime).ok()?;
    Some((url, mime))
}

pub fn entry_size(id: &str) -> i64 {
    let guard = ACTIVE_VAULT.lock().unwrap();
    guard
        .as_ref()
        .and_then(|v| v.get_entry(id))
        .map_or(-1, |e| e.size as i64)
}

pub fn read_thumb(id: &str) -> Option<Vec<u8>> {
    let guard = ACTIVE_VAULT.lock().unwrap();
    guard.as_ref()?.read_thumb(id).ok().flatten()
}

pub fn read_image_bytes(id: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let guard = ACTIVE_VAULT.lock().unwrap();
    guard.as_ref()?.read_all_bytes(id, max_bytes).ok()
}

pub fn save_thumb(id: &str, rgba: &[u8]) {
    let mut guard = ACTIVE_VAULT.lock().unwrap();
    if let Some(v) = guard.as_mut() {
        let _ = v.save_thumb(id, rgba);
    }
}

/// Stream decrypted bytes of vault entry `id` directly into an open OS pipe `fd` (takes ownership of `fd`).
pub fn stream_to_pipe_fd(id: &str, raw_fd: i32) {
    if raw_fd < 0 {
        return;
    }
    let open_info: Option<(std::path::PathBuf, VaultKey)> = {
        let guard = ACTIVE_VAULT.lock().unwrap();
        guard.as_ref().and_then(|v| {
            let e = v.get_entry(id)?;
            if e.is_dir { None } else { Some((v.blob_path(id), v.master_key())) }
        })
    };
    // SAFETY: `raw_fd` was detached from Android `ParcelFileDescriptor.detachFd()` exclusively for us.
    let mut pipe_file = unsafe { std::fs::File::from_raw_fd(raw_fd) };
    let Some((blob_path, key)) = open_info else {
        return;
    };
    let Ok(mut reader) = holo_vault::VaultReader::open(&blob_path, key) else {
        return;
    };
    let mut buf = [0u8; holo_vault::CHUNK_SIZE];
    use std::io::Write as _;
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if pipe_file.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        }
    }
}
