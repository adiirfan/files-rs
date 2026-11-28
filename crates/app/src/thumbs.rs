//! Asynchronous pure-Rust image thumbnail decoder that feeds decoded 128x128
//! premultiplied RGBA thumbnails straight into `Renderer`'s GPU texture atlas.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use holo_platform::render::Renderer;

use crate::bridge;

pub const THUMB_PX: u32 = 128;

struct Decoded {
    path: String,
    rgba: Option<Vec<u8>>,
}

struct Shared {
    queue: VecDeque<String>,
    queued: HashSet<String>,
    ready: Vec<Decoded>,
}

pub struct ThumbLoader {
    shared: Arc<(Mutex<Shared>, Condvar)>,
    failed: HashSet<String>,
}

impl ThumbLoader {
    pub fn spawn() -> ThumbLoader {
        let shared = Arc::new((
            Mutex::new(Shared {
                queue: VecDeque::new(),
                queued: HashSet::new(),
                ready: Vec::new(),
            }),
            Condvar::new(),
        ));
        let s = shared.clone();
        thread::Builder::new()
            .name("thumbs".into())
            .spawn(move || worker_loop(s))
            .expect("thumb thread");
        ThumbLoader { shared, failed: HashSet::new() }
    }

    pub fn drain_to_atlas(&mut self, gl: &glow::Context, r: &mut Renderer) -> bool {
        let ready = {
            let (lock, _) = &*self.shared;
            let mut s = lock.lock().unwrap();
            if s.ready.is_empty() {
                return false;
            }
            std::mem::take(&mut s.ready)
        };
        let mut any = false;
        for item in ready {
            match item.rgba {
                Some(px) => {
                    r.icon(gl, &item.path, &px, THUMB_PX, THUMB_PX);
                    any = true;
                }
                None => {
                    self.failed.insert(item.path);
                }
            }
        }
        any
    }

    pub fn uv(&mut self, r: &mut Renderer, path: &str) -> Option<[f32; 4]> {
        if let Some(uv) = r.icon_uv(path) {
            return Some(uv);
        }
        if self.failed.contains(path) {
            return None;
        }
        let (lock, cv) = &*self.shared;
        let mut s = lock.lock().unwrap();
        if s.queued.insert(path.to_string()) {
            // Keep queue bounded so fast scrolling prioritizes visible images.
            if s.queue.len() >= 32 {
                if let Some(old) = s.queue.pop_front() {
                    s.queued.remove(&old);
                }
            }
            s.queue.push_back(path.to_string());
            drop(s);
            cv.notify_one();
        }
        None
    }

    pub fn clear_pending(&mut self) {
        let (lock, _) = &*self.shared;
        let mut s = lock.lock().unwrap();
        s.queue.clear();
        s.queued.clear();
    }
}

fn worker_loop(shared: Arc<(Mutex<Shared>, Condvar)>) {
    loop {
        let path = {
            let (lock, cv) = &*shared;
            let mut s = lock.lock().unwrap();
            loop {
                if let Some(p) = s.queue.pop_back() {
                    break p;
                }
                s = cv.wait(s).unwrap();
            }
        };
        let rgba = decode_square_thumb(&path, THUMB_PX);
        let (lock, _) = &*shared;
        let mut s = lock.lock().unwrap();
        s.queued.remove(&path);
        s.ready.push(Decoded { path, rgba });
        drop(s);
        bridge::wake();
    }
}

fn decode_square_thumb(path: &str, size: u32) -> Option<Vec<u8>> {
    // Skip very large (>25 MB) raw files to keep decoding instant and memory bounded.
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > 25 * 1024 * 1024 {
        return None;
    }
    let img = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?.decode().ok()?;
    let thumb = img.resize_to_fill(size, size, image::imageops::FilterType::Triangle);
    let mut rgba = thumb.to_rgba8().into_raw();
    // Renderer expects premultiplied RGBA.
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u16;
        px[0] = ((px[0] as u16 * a) / 255) as u8;
        px[1] = ((px[1] as u16 * a) / 255) as u8;
        px[2] = ((px[2] as u16 * a) / 255) as u8;
    }
    Some(rgba)
}
