//! Live Android/Linux `inotify` directory watcher with eventfd wakeups and
//! burst debouncing so external file additions/deletions/renames refresh the UI.

use std::collections::HashMap;
use std::ffi::CString;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::bridge;

const DEBOUNCE_QUIET: Duration = Duration::from_millis(250);
const DEBOUNCE_MAX_WAIT: Duration = Duration::from_millis(600);
const WATCH_MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_CLOSE_WRITE
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

pub struct DirWatcher {
    desired: Arc<Mutex<Vec<String>>>,
    dirty: Arc<AtomicBool>,
    wake_fd: RawFd,
}

impl DirWatcher {
    pub fn spawn() -> DirWatcher {
        let desired = Arc::new(Mutex::new(Vec::<String>::new()));
        let dirty = Arc::new(AtomicBool::new(false));

        let inotify_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if inotify_fd < 0 {
            return DirWatcher { desired, dirty, wake_fd: -1 };
        }
        let wake_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if wake_fd < 0 {
            unsafe { libc::close(inotify_fd) };
            return DirWatcher { desired, dirty, wake_fd: -1 };
        }

        let d_clone = desired.clone();
        let dirty_clone = dirty.clone();
        thread::Builder::new()
            .name("dir-watcher".into())
            .spawn(move || watcher_loop(inotify_fd, wake_fd, d_clone, dirty_clone))
            .expect("dir watcher thread");

        DirWatcher { desired, dirty, wake_fd }
    }

    pub fn watch(&self, mut paths: Vec<String>) {
        paths.sort();
        paths.dedup();
        let mut guard = self.desired.lock().unwrap();
        if *guard == paths {
            return;
        }
        *guard = paths;
        drop(guard);
        if self.wake_fd >= 0 {
            let val: u64 = 1;
            unsafe {
                libc::write(self.wake_fd, (&val as *const u64).cast(), std::mem::size_of::<u64>());
            }
        }
    }

    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }
}

fn watcher_loop(
    inotify_fd: RawFd,
    wake_fd: RawFd,
    desired: Arc<Mutex<Vec<String>>>,
    dirty: Arc<AtomicBool>,
) {
    let mut watches: HashMap<String, i32> = HashMap::new();
    let mut active_paths: Vec<String> = Vec::new();
    let mut first_event_at: Option<Instant> = None;
    let mut flush_at: Option<Instant> = None;
    let mut buf = [0u8; 4096];

    loop {
        let now = Instant::now();
        let timeout_ms = match flush_at {
            Some(deadline) => deadline.saturating_duration_since(now).as_millis().min(i32::MAX as u128) as i32,
            None => -1,
        };

        let mut fds = [
            libc::pollfd { fd: inotify_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error().raw_os_error();
            if err == Some(libc::EINTR) {
                continue;
            }
            break;
        }

        if (fds[1].revents & libc::POLLIN) != 0 {
            let mut val: u64 = 0;
            loop {
                let n = unsafe { libc::read(wake_fd, (&mut val as *mut u64).cast(), std::mem::size_of::<u64>()) };
                if n <= 0 {
                    break;
                }
            }
            let target = desired.lock().unwrap().clone();
            if target != active_paths {
                sync_watches(inotify_fd, &mut watches, &target);
                active_paths = target;
                first_event_at = None;
                flush_at = None;
            }
        }

        if (fds[0].revents & libc::POLLIN) != 0 {
            let mut saw_event = false;
            loop {
                let n = unsafe { libc::read(inotify_fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    saw_event = true;
                } else {
                    break;
                }
            }
            if saw_event && !active_paths.is_empty() {
                let ev_now = Instant::now();
                let burst_start = *first_event_at.get_or_insert(ev_now);
                let capped = burst_start + DEBOUNCE_MAX_WAIT;
                flush_at = Some((ev_now + DEBOUNCE_QUIET).min(capped));
            }
        }

        if let Some(deadline) = flush_at
            && Instant::now() >= deadline
        {
            first_event_at = None;
            flush_at = None;
            dirty.store(true, Ordering::Release);
            bridge::wake();
        }
    }

    unsafe {
        libc::close(inotify_fd);
        libc::close(wake_fd);
    }
}

fn sync_watches(inotify_fd: RawFd, watches: &mut HashMap<String, i32>, target: &[String]) {
    watches.retain(|path, wd| {
        if target.binary_search(path).is_ok() {
            true
        } else {
            unsafe { libc::inotify_rm_watch(inotify_fd, *wd as u32) };
            false
        }
    });
    for path in target {
        if watches.contains_key(path) {
            continue;
        }
        let Ok(cpath) = CString::new(path.as_str()) else { continue };
        let wd = unsafe { libc::inotify_add_watch(inotify_fd, cpath.as_ptr(), WATCH_MASK) };
        if wd >= 0 {
            watches.insert(path.clone(), wd);
        }
    }
}
