//! Background worker pool for all filesystem, network share (SMB/SFTP/WebDAV/FTP),
//! cloud drive, category scanning, ZIP, and streaming transfer operations.
//! Keeps the OpenGL ES 3.0 render thread 100% non-blocking.

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use android_activity::AndroidApp;
use files_core::model::{BackendId, CategoryStats, ConnectionConfig, Entry, EntryKind, NavTarget, TransferProgress};
use files_vfs::{local, open_backend, transfer_items};
use holo_vault::Vault;

use crate::{bridge, thumbs, vault_mgr};

pub enum Job {
    List {
        gen_id: u64,
        target: NavTarget,
        roots: Vec<String>,
        favorites: HashSet<String>,
        connections: Vec<ConnectionConfig>,
    },
    ScanHome {
        roots: Vec<String>,
        favorites: HashSet<String>,
    },
    Mkdir {
        backend: BackendId,
        path: String,
        connections: Vec<ConnectionConfig>,
    },
    Rename {
        backend: BackendId,
        from: String,
        to: String,
        connections: Vec<ConnectionConfig>,
    },
    Delete {
        backend: BackendId,
        items: Vec<Entry>,
        use_trash: bool,
        local_root: String,
        connections: Vec<ConnectionConfig>,
    },
    RestoreTrash {
        local_root: String,
        path: String,
    },
    EmptyTrash {
        local_root: String,
    },
    ExtractArchive {
        archive_path: String,
        dest_dir: String,
    },
    CompressZip {
        items: Vec<Entry>,
        dest_zip: String,
    },
    Transfer {
        src: BackendId,
        dst: BackendId,
        dst_dir: String,
        items: Vec<Entry>,
        delete_source: bool,
        connections: Vec<ConnectionConfig>,
    },
    VaultCreate {
        storage_root: String,
        password: String,
    },
    VaultUnlockPassword {
        storage_root: String,
        password: String,
    },
    VaultUnlockRawKey {
        storage_root: String,
        raw_key: [u8; 32],
    },
    VaultMkdir {
        parent: String,
        name: String,
    },
    VaultRename {
        id: String,
        new_name: String,
    },
    VaultDelete {
        ids: Vec<String>,
    },
    VaultImport {
        items: Vec<Entry>,
        dest_vdir: String,
        delete_source: bool,
    },
    VaultExport {
        ids: Vec<String>,
        fallback_dir: String,
        remove_from_vault: bool,
    },
    VaultChangePassword {
        old_password: String,
        new_password: String,
    },
}

pub enum JobEvent {
    Listed {
        gen_id: u64,
        target: NavTarget,
        result: Result<Vec<Entry>, String>,
    },
    HomeScanned {
        stats: CategoryStats,
        recent: Vec<Entry>,
    },
    VaultUnlocked {
        created: bool,
        used_password: bool,
    },
    VaultAuthFailed(String),
    OpDone {
        message: String,
        refresh: bool,
    },
    OpFailed(String),
}

pub struct VfsWorker {
    queue: Arc<(Mutex<VecDeque<Job>>, Condvar)>,
    home_scan: Arc<(Mutex<Option<(Vec<String>, HashSet<String>)>>, Condvar)>,
    events: Arc<Mutex<Vec<JobEvent>>>,
    progress: Arc<Mutex<Option<TransferProgress>>>,
    cancel: Arc<AtomicBool>,
}

impl VfsWorker {
    pub fn spawn(app: &AndroidApp) -> VfsWorker {
        let queue = Arc::new((Mutex::new(VecDeque::<Job>::new()), Condvar::new()));
        let home_scan = Arc::new((Mutex::new(None::<(Vec<String>, HashSet<String>)>), Condvar::new()));
        let events = Arc::new(Mutex::new(Vec::<JobEvent>::new()));
        let progress = Arc::new(Mutex::new(None::<TransferProgress>));
        let cancel = Arc::new(AtomicBool::new(false));

        let q = queue.clone();
        let ev = events.clone();
        let pr = progress.clone();
        let cn = cancel.clone();
        let app_bg = app.clone();
        thread::Builder::new()
            .name("vfs-worker".into())
            .spawn(move || run(app_bg, q, ev, pr, cn))
            .expect("vfs worker thread");

        let hs = home_scan.clone();
        let ev_hs = events.clone();
        thread::Builder::new()
            .name("home-scanner".into())
            .spawn(move || run_home_scanner(hs, ev_hs))
            .expect("home scanner thread");

        VfsWorker { queue, home_scan, events, progress, cancel }
    }

    pub fn submit(&self, job: Job) {
        if let Job::ScanHome { roots, favorites } = job {
            let (lock, cv) = &*self.home_scan;
            *lock.lock().unwrap() = Some((roots, favorites));
            cv.notify_one();
            return;
        }
        let (lock, cv) = &*self.queue;
        let mut q = lock.lock().unwrap();
        // Coalesce stale List jobs when the user taps rapidly.
        if matches!(job, Job::List { .. }) {
            q.retain(|j| !matches!(j, Job::List { .. }));
        }
        q.push_back(job);
        drop(q);
        cv.notify_one();
    }

    pub fn drain_events(&self) -> Vec<JobEvent> {
        let mut ev = self.events.lock().unwrap();
        if ev.is_empty() {
            return Vec::new();
        }
        std::mem::take(&mut *ev)
    }

    pub fn transfer_progress(&self) -> Option<TransferProgress> {
        self.progress.lock().unwrap().clone()
    }

    pub fn cancel_transfer(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn push_event(events: &Mutex<Vec<JobEvent>>, ev: JobEvent) {
    events.lock().unwrap().push(ev);
    bridge::wake();
}

fn run_home_scanner(
    home_scan: Arc<(Mutex<Option<(Vec<String>, HashSet<String>)>>, Condvar)>,
    events: Arc<Mutex<Vec<JobEvent>>>,
) {
    loop {
        let (roots, favorites) = {
            let (lock, cv) = &*home_scan;
            let mut slot = lock.lock().unwrap();
            loop {
                if let Some(req) = slot.take() {
                    break req;
                }
                slot = cv.wait(slot).unwrap();
            }
        };
        let (stats, recent) = local::scan_stats(&roots, &favorites);
        push_event(&events, JobEvent::HomeScanned { stats, recent });
    }
}

fn run(
    app: AndroidApp,
    queue: Arc<(Mutex<VecDeque<Job>>, Condvar)>,
    events: Arc<Mutex<Vec<JobEvent>>>,
    progress: Arc<Mutex<Option<TransferProgress>>>,
    cancel: Arc<AtomicBool>,
) {
    loop {
        let job = {
            let (lock, cv) = &*queue;
            let mut q = lock.lock().unwrap();
            loop {
                if let Some(j) = q.pop_front() {
                    break j;
                }
                q = cv.wait(q).unwrap();
            }
        };

        match job {
            Job::List { gen_id, target, roots, favorites, connections } => {
                let res = match &target {
                    NavTarget::Directory { backend, path } => open_backend(backend, &connections)
                        .and_then(|mut b| b.list(path))
                        .map_err(|e| e.to_string()),
                    NavTarget::Category(cat) => Ok(local::scan_category(&roots, *cat, &favorites)),
                    NavTarget::Trash => {
                        let root = roots.first().map(String::as_str).unwrap_or("/storage/emulated/0");
                        Ok(local::list_trash(root))
                    }
                    NavTarget::Vault { path } => vault_mgr::list_dir_entries(path).map_err(|e| e.to_string()),
                    NavTarget::Archive { zip_path } => local::list_archive(zip_path).map_err(|e| e.to_string()),
                    NavTarget::BrowseHome | NavTarget::Settings => Ok(Vec::new()),
                };
                push_event(&events, JobEvent::Listed { gen_id, target, result: res });
            }
            Job::ScanHome { .. } => {}
            Job::Mkdir { backend, path, connections } => {
                match open_backend(&backend, &connections).and_then(|mut b| b.mkdir(&path)) {
                    Ok(()) => push_event(&events, JobEvent::OpDone { message: "Folder created".into(), refresh: true }),
                    Err(e) => push_event(&events, JobEvent::OpFailed(format!("Create failed: {e}"))),
                }
            }
            Job::Rename { backend, from, to, connections } => {
                match open_backend(&backend, &connections).and_then(|mut b| b.rename(&from, &to)) {
                    Ok(()) => push_event(&events, JobEvent::OpDone { message: "Renamed".into(), refresh: true }),
                    Err(e) => push_event(&events, JobEvent::OpFailed(format!("Rename failed: {e}"))),
                }
            }
            Job::Delete { backend, items, use_trash, local_root, connections } => {
                let mut err: Option<String> = None;
                if use_trash && matches!(backend, BackendId::Local(_)) {
                    for it in &items {
                        if let Err(e) = local::move_to_trash(&local_root, it) {
                            err = Some(e.to_string());
                            break;
                        }
                    }
                } else {
                    match open_backend(&backend, &connections) {
                        Ok(mut b) => {
                            for it in &items {
                                if let Err(e) = b.delete(&it.path, it.is_dir) {
                                    err = Some(e.to_string());
                                    break;
                                }
                            }
                        }
                        Err(e) => err = Some(e.to_string()),
                    }
                }
                match err {
                    None => push_event(
                        &events,
                        JobEvent::OpDone {
                            message: if use_trash {
                                format!("Moved {} item(s) to Trash", items.len())
                            } else {
                                format!("Deleted {} item(s)", items.len())
                            },
                            refresh: true,
                        },
                    ),
                    Some(e) => push_event(&events, JobEvent::OpFailed(format!("Delete failed: {e}"))),
                }
            }
            Job::RestoreTrash { local_root, path } => match local::restore_from_trash(&local_root, &path) {
                Ok(()) => push_event(&events, JobEvent::OpDone { message: "Restored from Trash".into(), refresh: true }),
                Err(e) => push_event(&events, JobEvent::OpFailed(format!("Restore failed: {e}"))),
            },
            Job::EmptyTrash { local_root } => match local::empty_trash(&local_root) {
                Ok(()) => push_event(&events, JobEvent::OpDone { message: "Trash emptied".into(), refresh: true }),
                Err(e) => push_event(&events, JobEvent::OpFailed(format!("Empty trash failed: {e}"))),
            },
            Job::ExtractArchive { archive_path, dest_dir } => match local::extract_archive(&archive_path, &dest_dir) {
                Ok(n) => push_event(&events, JobEvent::OpDone { message: format!("Extracted {n} file(s)"), refresh: true }),
                Err(e) => push_event(&events, JobEvent::OpFailed(format!("Extract failed: {e}"))),
            },
            Job::CompressZip { items, dest_zip } => {
                cancel.store(false, Ordering::Relaxed);
                let pr_clone = progress.clone();
                let res = local::compress_zip(&items, &dest_zip, &cancel, |p| {
                    *pr_clone.lock().unwrap() = Some(p);
                    bridge::wake();
                });
                *progress.lock().unwrap() = None;
                match res {
                    Ok(n) => push_event(&events, JobEvent::OpDone { message: format!("Compressed {n} file(s) to ZIP"), refresh: true }),
                    Err(e) => push_event(&events, JobEvent::OpFailed(format!("Compress failed: {e}"))),
                }
            }
            Job::Transfer { src, dst, dst_dir, items, delete_source, connections } => {
                cancel.store(false, Ordering::Relaxed);
                let pr_clone = progress.clone();
                let res = transfer_items(&src, &dst, &dst_dir, &items, delete_source, &connections, &cancel, |p| {
                    *pr_clone.lock().unwrap() = Some(p);
                    bridge::wake();
                });
                *progress.lock().unwrap() = None;
                match res {
                    Ok(()) => push_event(
                        &events,
                        JobEvent::OpDone {
                            message: format!("{} {} item(s)", if delete_source { "Moved" } else { "Copied" }, items.len()),
                            refresh: true,
                        },
                    ),
                    Err(e) => push_event(&events, JobEvent::OpFailed(format!("Transfer failed: {e}"))),
                }
            }
            Job::VaultCreate { storage_root, password } => {
                match Vault::create(Path::new(&storage_root), &password) {
                    Ok(v) => {
                        vault_mgr::set_unlocked(v);
                        push_event(&events, JobEvent::VaultUnlocked { created: true, used_password: true });
                    }
                    Err(e) => push_event(&events, JobEvent::VaultAuthFailed(e.to_string())),
                }
            }
            Job::VaultUnlockPassword { storage_root, password } => {
                match Vault::unlock_with_password(Path::new(&storage_root), &password) {
                    Ok(v) => {
                        vault_mgr::set_unlocked(v);
                        push_event(&events, JobEvent::VaultUnlocked { created: false, used_password: true });
                    }
                    Err(e) => push_event(&events, JobEvent::VaultAuthFailed(e.to_string())),
                }
            }
            Job::VaultUnlockRawKey { storage_root, raw_key } => {
                match Vault::unlock_with_raw_key(Path::new(&storage_root), raw_key) {
                    Ok(v) => {
                        vault_mgr::set_unlocked(v);
                        push_event(&events, JobEvent::VaultUnlocked { created: false, used_password: false });
                    }
                    Err(e) => push_event(&events, JobEvent::VaultAuthFailed(e.to_string())),
                }
            }
            Job::VaultMkdir { parent, name } => {
                let res = vault_mgr::with_vault(|v| v.mkdir(&parent, &name).map(|_| ()));
                match res {
                    Some(Ok(())) => push_event(&events, JobEvent::OpDone { message: "Vault folder created".into(), refresh: true }),
                    Some(Err(e)) => push_event(&events, JobEvent::OpFailed(format!("Create failed: {e}"))),
                    None => push_event(&events, JobEvent::OpFailed("Vault is locked".into())),
                }
            }
            Job::VaultRename { id, new_name } => {
                let res = vault_mgr::with_vault(|v| v.rename(&id, &new_name));
                match res {
                    Some(Ok(())) => push_event(&events, JobEvent::OpDone { message: "Renamed".into(), refresh: true }),
                    Some(Err(e)) => push_event(&events, JobEvent::OpFailed(format!("Rename failed: {e}"))),
                    None => push_event(&events, JobEvent::OpFailed("Vault is locked".into())),
                }
            }
            Job::VaultDelete { ids } => {
                let count = ids.len();
                let res = vault_mgr::with_vault(|v| {
                    for id in &ids {
                        v.delete(id)?;
                    }
                    Ok::<(), holo_vault::VaultError>(())
                });
                match res {
                    Some(Ok(())) => push_event(&events, JobEvent::OpDone { message: format!("Deleted {count} vault item(s)"), refresh: true }),
                    Some(Err(e)) => push_event(&events, JobEvent::OpFailed(format!("Delete failed: {e}"))),
                    None => push_event(&events, JobEvent::OpFailed("Vault is locked".into())),
                }
            }
            Job::VaultImport { items, dest_vdir, delete_source } => {
                cancel.store(false, Ordering::Relaxed);
                let total_bytes: u64 = items.iter().map(|i| i.size).sum();
                let total_items = items.len();
                let mut done_bytes = 0u64;
                let mut err: Option<String> = None;

                for (idx, it) in items.iter().enumerate() {
                    if cancel.load(Ordering::Relaxed) {
                        err = Some("Cancelled".into());
                        break;
                    }
                    let src = Path::new(&it.path);
                    let thumb = if !it.is_dir && matches!(it.kind, EntryKind::Image | EntryKind::Video) {
                        thumbs::make_thumb_rgba(&app, &it.path, it.kind == EntryKind::Video)
                    } else {
                        None
                    };
                    let pr_clone = progress.clone();
                    let label = format!("Encrypting {}", it.name);
                    *pr_clone.lock().unwrap() = Some(TransferProgress {
                        label: label.clone(),
                        done_bytes,
                        total_bytes,
                        done_items: idx,
                        total_items,
                    });
                    bridge::wake();

                    let r = vault_mgr::with_vault(|v| {
                        if it.is_dir {
                            v.import_dir(src, &dest_vdir, delete_source, &cancel, &mut |n, sub| {
                                done_bytes += n;
                                *pr_clone.lock().unwrap() = Some(TransferProgress {
                                    label: format!("Encrypting {sub}"),
                                    done_bytes,
                                    total_bytes,
                                    done_items: idx,
                                    total_items,
                                });
                                bridge::wake();
                            })
                            .map(|_| ())
                        } else {
                            v.import_file(src, &dest_vdir, delete_source, thumb.as_deref(), &cancel, |n| {
                                done_bytes += n;
                                *pr_clone.lock().unwrap() = Some(TransferProgress {
                                    label: label.clone(),
                                    done_bytes,
                                    total_bytes,
                                    done_items: idx,
                                    total_items,
                                });
                                bridge::wake();
                            })
                            .map(|_| ())
                        }
                    });
                    match r {
                        Some(Ok(())) => {}
                        Some(Err(e)) => {
                            err = Some(e.to_string());
                            break;
                        }
                        None => {
                            err = Some("Vault is locked".into());
                            break;
                        }
                    }
                }
                *progress.lock().unwrap() = None;
                match err {
                    None => push_event(
                        &events,
                        JobEvent::OpDone {
                            message: format!("Locked {total_items} item(s) in Private Vault"),
                            refresh: true,
                        },
                    ),
                    Some(e) => push_event(&events, JobEvent::OpFailed(format!("Vault import failed: {e}"))),
                }
            }
            Job::VaultExport { ids, fallback_dir, remove_from_vault } => {
                cancel.store(false, Ordering::Relaxed);
                let total_items = ids.len();
                let mut done_bytes = 0u64;
                let mut err: Option<String> = None;
                let fb = Path::new(&fallback_dir);

                for (idx, id) in ids.iter().enumerate() {
                    if cancel.load(Ordering::Relaxed) {
                        err = Some("Cancelled".into());
                        break;
                    }
                    let pr_clone = progress.clone();
                    let r = vault_mgr::with_vault(|v| {
                        v.export_entry(id, None, fb, remove_from_vault, &cancel, &mut |n, name| {
                            done_bytes += n;
                            *pr_clone.lock().unwrap() = Some(TransferProgress {
                                label: format!("Restoring {name}"),
                                done_bytes,
                                total_bytes: 0,
                                done_items: idx,
                                total_items,
                            });
                            bridge::wake();
                        })
                        .map(|_| ())
                    });
                    match r {
                        Some(Ok(())) => {}
                        Some(Err(e)) => {
                            err = Some(e.to_string());
                            break;
                        }
                        None => {
                            err = Some("Vault is locked".into());
                            break;
                        }
                    }
                }
                *progress.lock().unwrap() = None;
                match err {
                    None => push_event(
                        &events,
                        JobEvent::OpDone {
                            message: format!("Restored {total_items} item(s) out of Private Vault"),
                            refresh: true,
                        },
                    ),
                    Some(e) => push_event(&events, JobEvent::OpFailed(format!("Restore failed: {e}"))),
                }
            }
            Job::VaultChangePassword { old_password, new_password } => {
                let res = vault_mgr::with_vault(|v| v.change_password(&old_password, &new_password));
                match res {
                    Some(Ok(())) => push_event(&events, JobEvent::OpDone { message: "Vault password updated".into(), refresh: false }),
                    Some(Err(e)) => push_event(&events, JobEvent::OpFailed(e.to_string())),
                    None => push_event(&events, JobEvent::OpFailed("Vault is locked".into())),
                }
            }
        }
    }
}
