//! Android entry point for `files-rs`: pure-Rust Holo GPU file manager.
#![cfg(target_os = "android")]

mod bridge;
mod thumbs;
mod ui;
mod vault_mgr;
mod watcher;
mod worker;

pub(crate) use holo_platform::{gl_surface, refresh, render, update, vsync};

holo_platform::updater_jni!(Java_dev_filesrs_app_Updater_onUpdate, crate::bridge::wake);

use std::path::PathBuf;
use std::time::{Duration, Instant};

use android_activity::input::{Axis, InputEvent, KeyAction, Keycode, MotionAction};
use android_activity::{AndroidApp, InputStatus, MainEvent, PollEvent};
use files_core::frame::FrameScheduler;
use files_core::geometry::Insets;
use files_core::refresh::{RateVote, RefreshPolicy};
use files_draw::batch::Batch;

use gl_surface::GlSurface;
use render::Renderer;
use thumbs::{THUMB_PX, ThumbLoader};
use ui::{FilesUi, Touch, TouchKind};

const ANIM_STEP: Duration = Duration::from_millis(20);
const VSYNC_FALLBACK: Duration = Duration::from_millis(50);

#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    let logger = android_logger::AndroidLogger::new(
        android_logger::Config::default().with_max_level(log::LevelFilter::Info).with_tag("filesrs"),
    );
    if log::set_logger(Box::leak(Box::new(QuietLogger(logger)))).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    log::info!("files-rs android_main start");
    bridge::init(&app);

    let data_dir = app.internal_data_path().unwrap_or_else(|| PathBuf::from("/data/local/tmp"));
    let _ = std::fs::create_dir_all(&data_dir);
    let density = app.config().density().unwrap_or(160) as f32 / 160.0;

    let mut sched = FrameScheduler::new();
    let mut gfx: Option<GlSurface> = None;
    let mut renderer: Option<Renderer> = None;
    let mut batch = Batch::new();
    let mut thumbs = ThumbLoader::spawn(&app);
    let mut ui = FilesUi::new(&app, data_dir, density);

    let mut first_frame = true;
    let mut surface_fresh = false;
    let mut last_insets: Option<Insets> = None;
    let mut visible = true;
    let mut quit = false;
    let mut policy = RefreshPolicy::new();
    let mut vote = RateVote::Idle;
    let frame_rate = refresh::FrameRate::new(&app);
    let vsync = vsync::Vsync::new();
    let mut waiting_since: Option<Instant> = None;

    while !quit {
        let now = Instant::now();
        let has_surface = gfx.as_ref().is_some_and(GlSurface::has_surface);
        let frame_wake = match &vsync {
            Some(v) if has_surface && sched.should_draw(now) => {
                v.request();
                let since = *waiting_since.get_or_insert(now);
                Some(VSYNC_FALLBACK.saturating_sub(now.duration_since(since)))
            }
            _ if has_surface => sched.next_wake(now),
            _ => None,
        };
        let timeout = [frame_wake, policy.next_check(now), ui.next_wake(now)]
            .into_iter()
            .flatten()
            .fold(Duration::from_secs(5), Duration::min);

        app.poll_events(Some(timeout), |event| {
            if let PollEvent::Main(main) = event {
                match main {
                    MainEvent::InitWindow { .. } => {
                        if let Some(window) = app.native_window() {
                            let res = match gfx.as_mut() {
                                Some(g) => g.resume(&window),
                                None => GlSurface::new(&window).map(|g| gfx = Some(g)),
                            };
                            if let Err(e) = res {
                                log::error!("GL setup failed: {e}");
                            }
                            surface_fresh = true;
                            sched.request_redraw();
                            frame_rate.apply(&window, vote);
                        }
                    }
                    MainEvent::TerminateWindow { .. } => {
                        if let Some(g) = gfx.as_mut() {
                            g.suspend();
                        }
                        surface_fresh = false;
                    }
                    MainEvent::Resume { .. } => {
                        visible = true;
                        ui.on_resume(&app);
                        sched.request_redraw();
                    }
                    MainEvent::Pause => {
                        visible = false;
                        ui.on_pause();
                    }
                    MainEvent::Stop => {
                        visible = false;
                        ui.on_pause();
                        ui.on_background(&app);
                    }
                    MainEvent::RedrawNeeded { .. } => {
                        let now = Instant::now();
                        if gfx.as_ref().is_some_and(GlSurface::has_surface) {
                            waiting_since = None;
                            draw_frame(
                                &app, &mut gfx, &mut renderer, &mut batch, &mut ui, &mut thumbs,
                                &frame_rate, vote, &mut last_insets, &mut first_frame, &mut surface_fresh,
                                &mut sched, now,
                            );
                        } else {
                            sched.request_redraw();
                        }
                    }
                    MainEvent::WindowResized { .. }
                    | MainEvent::ContentRectChanged { .. }
                    | MainEvent::ConfigChanged { .. } => sched.request_redraw(),
                    MainEvent::Destroy => quit = true,
                    _ => {}
                }
            }
        });

        let now = Instant::now();
        let input = drain_input(&app);
        if !input.touches.is_empty() {
            policy.note_activity(now);
            sched.request_redraw();
        }
        for t in input.touches {
            if ui.touch(&app, t) {
                sched.request_redraw();
            }
        }
        if ui.tick(&app, now) {
            sched.request_redraw();
        }
        if input.back || bridge::take_back() {
            if ui.back(&app, now) {
                sched.request_redraw();
            } else {
                // At root with nothing open: let Android minimize the app.
                let _ = holo_platform::jni_util::with_activity(&app, |env, act| {
                    env.call_method(act, jni::jni_str!("moveTaskToBack"), jni::jni_sig!("(Z)Z"), &[jni::objects::JValue::Bool(true)])?;
                    Ok(())
                });
            }
        }
        if let Some(state) = bridge::take_text() {
            ui.on_text(&state.text);
            sched.request_redraw();
        }
        if bridge::take_action() {
            ui.on_ime_action(&app);
            sched.request_redraw();
        }
        if let Some(uri) = bridge::take_oauth_callback() {
            ui.on_oauth_callback(&uri);
            sched.request_redraw();
        }
        if let Some(bio) = bridge::take_vault_bio() {
            ui.on_vault_bio(&app, bio);
            sched.request_redraw();
        }
        if update::take_changed() {
            sched.request_redraw();
        }
        if ui.poll_worker(&app) {
            sched.request_redraw();
        }
        if ui.take_clear_thumb_failures() {
            thumbs.clear_failed();
        }
        if let (Some(g), Some(r)) = (gfx.as_ref().filter(|g| g.has_surface()), renderer.as_mut())
            && thumbs.drain_to_atlas(g.gl(), r)
        {
            sched.request_redraw();
        }
        if let Some(level) = bridge::take_trim() {
            if level >= 40 && !visible {
                thumbs.clear_pending();
                if let Some(r) = renderer.as_mut() {
                    r.trim_glyphs();
                }
            }
        }

        let now = Instant::now();
        let tick = vsync.as_ref().and_then(|v| v.take_tick());
        let on_beat = surface_fresh
            || vsync.is_none()
            || tick.is_some()
            || waiting_since.is_some_and(|t| now.duration_since(t) >= VSYNC_FALLBACK);
        if sched.should_draw(now) && on_beat {
            waiting_since = None;
            if let Some(v) = vsync.as_ref().filter(|_| sched.is_animating()) {
                v.request();
            }
            draw_frame(
                &app, &mut gfx, &mut renderer, &mut batch, &mut ui, &mut thumbs,
                &frame_rate, vote, &mut last_insets, &mut first_frame, &mut surface_fresh,
                &mut sched, now,
            );
        }

        if sched.is_animating() {
            policy.note_activity(now);
        }
        if let Some(v) = policy.update(now) {
            vote = v;
            if let Some(window) = app.native_window() {
                frame_rate.apply(&window, vote);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_frame(
    app: &AndroidApp,
    gfx: &mut Option<GlSurface>,
    renderer: &mut Option<Renderer>,
    batch: &mut Batch,
    ui: &mut FilesUi,
    thumbs: &mut ThumbLoader,
    frame_rate: &refresh::FrameRate,
    vote: RateVote,
    last_insets: &mut Option<Insets>,
    first_frame: &mut bool,
    surface_fresh: &mut bool,
    sched: &mut FrameScheduler,
    now: Instant,
) {
    let mut again = false;
    if let (Some(g), Some(w)) = (gfx.as_mut(), app.native_window()) {
        if g.outgrown(&w) {
            let _ = g.resume(&w);
            *surface_fresh = true;
            frame_rate.apply(&w, vote);
        }
    }
    if let Some(g) = gfx.as_ref().filter(|g| g.has_surface()) {
        let r = renderer.get_or_insert_with(|| {
            let mut r = Renderer::new(g.gl(), render::RendererConfig::GALLERY);
            r.set_glyph_budget(Duration::from_nanos(frame_rate.period_ns() as u64 / 5));
            r
        });
        r.reserve_icons(g.gl(), 96, THUMB_PX);
        thumbs.drain_to_atlas(g.gl(), r);

        let complete = *first_frame || *surface_fresh;
        let saved = complete.then(|| r.set_glyph_budget(Duration::MAX));

        r.begin_frame();
        batch.clear();
        let screen = g.size();
        let ins = insets(app, screen, last_insets);
        let moving = ui.draw(g.gl(), r, batch, thumbs, screen, ins, now);
        r.draw(g.gl(), batch, screen);

        if let Some(b) = saved {
            r.set_glyph_budget(b);
        }
        if let Err(e) = g.swap() {
            log::error!("swap failed: {e}");
        }
        *first_frame = false;
        *surface_fresh = false;
        if moving {
            sched.animate_until(now + ANIM_STEP);
        }
        again = r.wants_redraw();
    }
    sched.frame_drawn(now);
    if again {
        sched.request_redraw();
    }
}

fn insets(app: &AndroidApp, (w, h): (i32, i32), last: &mut Option<Insets>) -> Insets {
    let d = app.config().density().unwrap_or(160) as f32 / 160.0;
    let fallback = Insets { top: 24.0 * d, bottom: 48.0 * d, left: 0.0, right: 0.0 };
    if let Some([top, bottom, left, right]) = bridge::bar_insets() {
        let mut ins = Insets { top: top as f32, bottom: bottom as f32, left: left as f32, right: right as f32 };
        if ins.bottom > 100.0 * d {
            ins.bottom = last.map_or(fallback.bottom, |l| l.bottom);
        }
        *last = Some(ins);
        return ins;
    }
    let r = app.content_rect();
    if r.right <= r.left || r.bottom <= r.top {
        return last.unwrap_or(fallback);
    }
    let mut ins = Insets {
        top: r.top as f32,
        bottom: (h - r.bottom).max(0) as f32,
        left: r.left as f32,
        right: (w - r.right).max(0) as f32,
    };
    if ins.bottom > 100.0 * d {
        ins.bottom = last.map_or(fallback.bottom, |l| l.bottom);
    }
    *last = Some(ins);
    ins
}

#[derive(Default)]
struct InputOut {
    touches: Vec<Touch>,
    back: bool,
}

fn drain_input(app: &AndroidApp) -> InputOut {
    let mut out = InputOut::default();
    let Ok(mut iter) = app.input_events_iter() else { return out };
    let (now, mono_now) = (Instant::now(), monotonic_ns());
    while iter.next(|event| match event {
        InputEvent::KeyEvent(key) if key.key_code() == Keycode::Back => {
            if key.action() == KeyAction::Up {
                out.back = true;
            }
            InputStatus::Handled
        }
        InputEvent::MotionEvent(m) => {
            let kind = match m.action() {
                MotionAction::Down => Some(TouchKind::Down),
                MotionAction::Move => Some(TouchKind::Move),
                MotionAction::Up => Some(TouchKind::Up),
                MotionAction::Cancel => Some(TouchKind::Cancel),
                _ => None,
            };
            if let Some(kind) = kind {
                let at = |ns: i64| now.checked_sub(Duration::from_nanos((mono_now - ns).max(0) as u64)).unwrap_or(now);
                let p = m.pointer_at_index(0);
                if kind == TouchKind::Move {
                    for h in p.history() {
                        out.touches.push(Touch { kind, x: h.axis_value(Axis::X), y: h.axis_value(Axis::Y), t: at(h.event_time()) });
                    }
                }
                out.touches.push(Touch { kind, x: p.x(), y: p.y(), t: at(m.event_time()) });
            }
            InputStatus::Handled
        }
        _ => InputStatus::Unhandled,
    }) {}
    out
}

fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

struct QuietLogger(android_logger::AndroidLogger);
impl log::Log for QuietLogger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        self.0.enabled(m)
    }
    fn log(&self, r: &log::Record) {
        let spurious = r.target().starts_with("android_activity")
            && r.args().as_str().is_some_and(|s| s.starts_with("Spurious ALOOPER_POLL_CALLBACK"));
        if !spurious {
            self.0.log(r);
        }
    }
    fn flush(&self) {
        self.0.flush();
    }
}
