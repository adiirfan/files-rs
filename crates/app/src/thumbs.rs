//! Asynchronous image (pure Rust) and video (Android ThumbnailUtils) thumbnail
//! decoder that feeds decoded 128x128 premultiplied RGBA thumbnails straight
//! into `Renderer`'s GPU texture atlas.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use android_activity::AndroidApp;
use holo_platform::render::Renderer;

use crate::bridge;
use crate::vault_mgr;

pub const THUMB_PX: u32 = 128;

/// Generate a 128x128 premultiplied RGBA thumbnail for any local image or video (used when importing to Vault).
pub fn make_thumb_rgba(app: &AndroidApp, path: &str, is_video: bool) -> Option<Vec<u8>> {
    if is_video {
        bridge::video_thumbnail(app, path, THUMB_PX)
    } else {
        decode_square_thumb(path, THUMB_PX)
    }
}

struct Decoded {
    key: String,
    rgba: Option<Vec<u8>>,
}

struct Shared {
    queue: VecDeque<(String, String, bool)>,
    queued: HashSet<String>,
    ready: Vec<Decoded>,
}

pub struct ThumbLoader {
    shared: Arc<(Mutex<Shared>, Condvar)>,
    failed: HashSet<String>,
}

impl ThumbLoader {
    pub fn spawn(app: &AndroidApp) -> ThumbLoader {
        let shared = Arc::new((
            Mutex::new(Shared {
                queue: VecDeque::new(),
                queued: HashSet::new(),
                ready: Vec::new(),
            }),
            Condvar::new(),
        ));
        for i in 0..2 {
            let s = shared.clone();
            let a = app.clone();
            thread::Builder::new()
                .name(format!("thumbs-{i}"))
                .spawn(move || worker_loop(a, s))
                .expect("thumb thread");
        }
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
                Some(px) if px.len() == (THUMB_PX * THUMB_PX * 4) as usize => {
                    r.icon(gl, &item.key, &px, THUMB_PX, THUMB_PX);
                    any = true;
                }
                _ => {
                    self.failed.insert(item.key);
                }
            }
        }
        any
    }

    pub fn uv(&mut self, r: &mut Renderer, path: &str, modified: i64, size: u64, is_video: bool) -> Option<[f32; 4]> {
        let key = format!("{path}#{modified}#{size}");
        if let Some(uv) = r.icon_uv(&key) {
            return Some(uv);
        }
        if self.failed.contains(&key) {
            return None;
        }
        let (lock, cv) = &*self.shared;
        let mut s = lock.lock().unwrap();
        if s.queued.insert(key.clone()) {
            // Keep queue bounded so fast scrolling prioritizes visible media.
            if s.queue.len() >= 48 {
                if let Some((old_key, _, _)) = s.queue.pop_front() {
                    s.queued.remove(&old_key);
                }
            }
            s.queue.push_back((key, path.to_string(), is_video));
            drop(s);
            cv.notify_one();
        }
        None
    }

    pub fn clear_failed(&mut self) {
        self.failed.clear();
    }

    pub fn clear_pending(&mut self) {
        let (lock, _) = &*self.shared;
        let mut s = lock.lock().unwrap();
        s.queue.clear();
        s.queued.clear();
    }
}

fn worker_loop(app: AndroidApp, shared: Arc<(Mutex<Shared>, Condvar)>) {
    loop {
        let (key, path, is_video) = {
            let (lock, cv) = &*shared;
            let mut s = lock.lock().unwrap();
            loop {
                if let Some(job) = s.queue.pop_back() {
                    break job;
                }
                s = cv.wait(s).unwrap();
            }
        };
        let rgba = if let Some(vid) = vault_mgr::strip_vault_id(&path) {
            if let Some(cached) = vault_mgr::read_thumb(vid)
                && cached.len() == (THUMB_PX * THUMB_PX * 4) as usize
            {
                Some(cached)
            } else if !is_video {
                vault_mgr::read_image_bytes(vid, 25 * 1024 * 1024)
                    .and_then(|bytes| decode_square_thumb_bytes(&bytes, THUMB_PX))
                    .inspect(|px| vault_mgr::save_thumb(vid, px))
            } else {
                None
            }
        } else if is_video {
            bridge::video_thumbnail(&app, &path, THUMB_PX)
        } else {
            decode_square_thumb(&path, THUMB_PX)
        };
        let (lock, _) = &*shared;
        let mut s = lock.lock().unwrap();
        s.queued.remove(&key);
        s.ready.push(Decoded { key, rgba });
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
    finish_thumb(img, size)
}

fn decode_square_thumb_bytes(bytes: &[u8], size: u32) -> Option<Vec<u8>> {
    let img = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    finish_thumb(img, size)
}

fn finish_thumb(img: image::DynamicImage, size: u32) -> Option<Vec<u8>> {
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
