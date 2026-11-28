//! Background worker pool for all filesystem, network share (SMB/SFTP/WebDAV/FTP),
//! cloud drive, category scanning, ZIP, and streaming transfer operations.
//! Keeps the OpenGL ES 3.0 render thread 100% non-blocking.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use files_core::model::{BackendId, Category, CategoryStats, ConnectionConfig, Entry, NavTarget, TransferProgress};
use files_vfs::{local, open_backend, transfer_items};

use crate::bridge;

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
    ExtractZip {
        zip_path: String,
        dest_dir: String,
    },
    Transfer {
        src: BackendId,
        dst: BackendId,
        dst_dir: String,
        items: Vec<Entry>,
        delete_source: bool,
        connections: Vec<ConnectionConfig>,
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
    OpDone {
        message: String,
        refresh: bool,
    },
    OpFailed(String),
}

pub struct VfsWorker {
    queue: Arc<(Mutex<VecDeque<Job>>, Condvar)>,
    events: Arc<Mutex<Vec<JobEvent>>>,
    progress: Arc<Mutex<Option<TransferProgress>>>,
    cancel: Arc<AtomicBool>,
}

impl VfsWorker {
    pub fn spawn() -> VfsWorker {
        let queue = Arc::new((Mutex::new(VecDeque::<Job>::new()), Condvar::new()));
        let events = Arc::new(Mutex::new(Vec::<JobEvent>::new()));
        let progress = Arc::new(Mutex::new(None::<TransferProgress>));
        let cancel = Arc::new(AtomicBool::new(false));

        let q = queue.clone();
        let ev = events.clone();
        let pr = progress.clone();
        let cn = cancel.clone();
        thread::Builder::new()
            .name("vfs-worker".into())
            .spawn(move || run(q, ev, pr, cn))
            .expect("vfs worker thread");

        VfsWorker { queue, events, progress, cancel }
    }

    pub fn submit(&self, job: Job) {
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

fn run(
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
                    NavTarget::Archive { zip_path } => local::list_zip(zip_path).map_err(|e| e.to_string()),
                    NavTarget::BrowseHome | NavTarget::Settings => Ok(Vec::new()),
                };
                push_event(&events, JobEvent::Listed { gen_id, target, result: res });
            }
            Job::ScanHome { roots, favorites } => {
                let (stats, recent) = local::scan_stats(&roots, &favorites);
                push_event(&events, JobEvent::HomeScanned { stats, recent });
            }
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
            Job::ExtractZip { zip_path, dest_dir } => match local::extract_zip(&zip_path, &dest_dir) {
                Ok(n) => push_event(&events, JobEvent::OpDone { message: format!("Extracted {n} file(s)"), refresh: true }),
                Err(e) => push_event(&events, JobEvent::OpFailed(format!("Extract failed: {e}"))),
            },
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
        }
    }
}
