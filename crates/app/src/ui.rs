//! Complete Holo (Android 4) GPU UI for `files-rs`:
//! - Responsive Sidebar (slide-out on phone, pinned on landscape/tablet)
//! - Browse Home (Google Files parity: storage meter, categories, large files, recent)
//! - Directory / Category / Archive / Trash / LAN Share / Cloud Drive list & grid views
//! - Contextual multi-select bar, cross-storage clipboard paste bar, transfer progress bar
//! - Holo dark popups, New Folder / Rename / Add Connection (SMB/SFTP/WebDAV/FTP/Cloud) dialogs
//! - Holo Settings screen

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use android_activity::AndroidApp;
use files_core::browser::{BrowserState, join_path};
use files_core::geometry::{Insets, LayoutMetrics, R4, inside};
use files_core::longpress::{LONG_PRESS, LongPress};
use files_core::model::{
    BackendId, Category, CategoryStats, ClipMode, ConnectionConfig, Entry, EntryKind, NavTarget,
    Protocol, SortBy, ViewMode, format_bytes, format_date,
};
use files_core::scroll::{ListGesture, Scroller};
use files_core::settings::Settings;
use files_draw::batch::Batch;
use files_draw::{Rect, Rgba};
use holo_platform::fonts::Weight;
use holo_platform::holo::{self, BAR, BLACK, DIVIDER, PLACEHOLDER, ROW_LINE, TEXT_QUIET, WHITE};
use holo_platform::render::Renderer;
use holo_platform::update;

use crate::bridge::{self, VaultBioResult};
use crate::thumbs::ThumbLoader;
use crate::vault_mgr;
use crate::watcher::DirWatcher;
use crate::worker::{Job, JobEvent, VfsWorker};

const POPUP_BG: u32 = 0x1C1C1C;
const POPUP_BORDER: u32 = 0x3A3A3A;
const POPUP_LINE: u32 = 0x333333;
const SIDEBAR_BG: u32 = 0x0D0D0D;
const CARD_BG: u32 = 0x101010;
const BOX_FILL: u32 = 0x1A1A1A;
const BOX_EDGE: u32 = 0x8C8C8C;
const SIDEBAR_ANIM: Duration = Duration::from_millis(190);
const TOAST_DUR: Duration = Duration::from_secs(2);
const PULL_REFRESH_DP: f32 = 72.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TouchKind {
    Down,
    Move,
    Up,
    Cancel,
}

#[derive(Clone, Copy, Debug)]
pub struct Touch {
    pub kind: TouchKind,
    pub x: f32,
    pub y: f32,
    pub t: Instant,
}

#[derive(Clone, Copy, Debug)]
struct Slide {
    from: f32,
    to: f32,
    start: Instant,
    dur: Duration,
}

#[derive(Clone, Debug)]
enum Dialog {
    NewMenu,
    SortMenu,
    ItemMenu(Entry),
    TextInput {
        title: String,
        value: String,
        kind: TextInputKind,
    },
    AddConnection {
        is_cloud: bool,
        protocol: Protocol,
        active_field: usize,
        fields: [String; 6], // [name, host, port, share/bucket, user, secret/token]
    },
    #[allow(dead_code)]
    ConfirmDeleteConn(String),
    VaultSetup {
        active_field: usize,
        pwd: String,
        confirm: String,
    },
    VaultUnlock {
        pwd: String,
        has_bio: bool,
    },
    VaultChangePwd {
        active_field: usize,
        old_pwd: String,
        new_pwd: String,
    },
}

#[derive(Clone, Debug)]
enum TextInputKind {
    NewFolder,
    Rename(Entry),
    CompressZip {
        dest_dir: String,
        items: Vec<Entry>,
    },
}

#[derive(Clone, Debug, PartialEq)]
enum Hit {
    HeaderLeft,
    HeaderRight,
    SelClose,
    SelCopy,
    SelMove,
    SelShare,
    SelDelete,
    SearchField,
    SearchClear,
    TransferCancel,
    ClipPaste,
    ClipCancel,
    BottomNew,
    BottomSelect,
    BottomView,
    BottomSort,
    // Browse Home hits
    PermBanner,
    HomeStorageCard,
    HomeVaultCard,
    HomeCategory(Category),
    HomeLargeFiles,
    HomeRecent(usize),
    // List/Grid hits
    EntryRow(usize),
    EntryCheck(usize),
    EntryMenu(usize),
    // Sidebar hits
    SideBrowse,
    SideVolume(usize),
    SideVault,
    SideTrash,
    SideAddShare,
    SideShare(usize),
    SideAddCloud,
    SideCloud(usize),
    SideSettings,
    // Settings hits
    SettingRow(usize),
    // Overlay
    OverlayOutside,
}

pub struct FilesUi {
    data_dir: PathBuf,
    density: f32,
    settings: Settings,
    has_permission: bool,
    volumes: Vec<files_core::model::VolumeInfo>,
    connections: Vec<ConnectionConfig>,
    browser: BrowserState,
    stats: CategoryStats,
    recent: Vec<Entry>,
    worker: VfsWorker,
    watcher: DirWatcher,
    list_gen: u64,
    paused: bool,
    refreshing: bool,
    manual_refresh: bool,
    clear_thumb_failures: bool,

    // Sidebar slide state (0 = closed, 1 = open)
    sidebar_shown: f32,
    sidebar_slide: Option<Slide>,
    sidebar_scroller: Scroller,
    content_scroller: Scroller,

    search_focused: bool,
    dialog: Option<Dialog>,
    dialog_error: Option<String>,
    toast: Option<(String, Instant)>,

    metrics: Option<LayoutMetrics>,
    pressed: Option<Hit>,
    press: LongPress,
    press_entry: Option<usize>,
    in_sidebar_touch: bool,
    in_content_touch: bool,
    touch_down_pos: Option<(f32, f32)>,
    edge_open_armed: bool,
    pending_vault_import: Option<Vec<Entry>>,
    external_vault_view: bool,
}

impl FilesUi {
    pub fn new(app: &AndroidApp, data_dir: PathBuf, density: f32) -> FilesUi {
        let settings = std::fs::read_to_string(data_dir.join("settings.txt"))
            .ok()
            .map(|s| Settings::from_text(&s))
            .unwrap_or_default();
        holo::set_accent(settings.accent.rgb());
        let favorites: HashSet<String> = std::fs::read_to_string(data_dir.join("favorites.txt"))
            .ok()
            .map(|s| s.lines().filter(|l| !l.is_empty()).map(String::from).collect())
            .unwrap_or_default();
        let connections = files_vfs::load_connections(&data_dir);
        let has_permission = bridge::has_storage_permission(app);
        let volumes = bridge::storage_volumes(app);
        let worker = VfsWorker::spawn(app);
        let watcher = DirWatcher::spawn();

        let mut browser = BrowserState::default();
        browser.favorites = favorites;

        let mut ui = FilesUi {
            data_dir,
            density,
            settings,
            has_permission,
            volumes,
            connections,
            browser,
            stats: CategoryStats::default(),
            recent: Vec::new(),
            worker,
            watcher,
            list_gen: 0,
            paused: false,
            refreshing: false,
            manual_refresh: false,
            clear_thumb_failures: false,
            sidebar_shown: 0.0,
            sidebar_slide: None,
            sidebar_scroller: Scroller::new(8.0 * density, density),
            content_scroller: Scroller::new(8.0 * density, density),
            search_focused: false,
            dialog: None,
            dialog_error: None,
            toast: None,
            metrics: None,
            pressed: None,
            press: LongPress::new(LONG_PRESS, 12.0 * density),
            press_entry: None,
            in_sidebar_touch: false,
            in_content_touch: false,
            touch_down_pos: None,
            edge_open_armed: false,
            pending_vault_import: None,
            external_vault_view: false,
        };
        ui.refresh_home();
        ui.sync_watcher();
        ui
    }

    pub fn take_clear_thumb_failures(&mut self) -> bool {
        std::mem::take(&mut self.clear_thumb_failures)
    }

    pub fn on_pause(&mut self) {
        self.paused = true;
        self.watcher.watch(Vec::new());
    }

    pub fn on_resume(&mut self, app: &AndroidApp) {
        self.external_vault_view = false;
        let in_vault = matches!(self.browser.current, NavTarget::Vault { .. }) && vault_mgr::is_unlocked();
        bridge::set_secure_screen(app, in_vault);
        let perm = bridge::has_storage_permission(app);
        let perm_changed = perm != self.has_permission;
        self.has_permission = perm;
        self.volumes = bridge::storage_volumes(app);
        let returning = self.paused;
        self.paused = false;
        self.sync_watcher();
        if perm_changed || returning {
            self.clear_thumb_failures = true;
            self.refresh_home();
            if self.browser.current != NavTarget::BrowseHome && self.browser.current != NavTarget::Settings {
                if perm_changed {
                    self.reload_current();
                } else {
                    self.reload_current_silent();
                }
            }
        }
    }

    pub fn on_background(&mut self, app: &AndroidApp) {
        if vault_mgr::is_unlocked() && !self.external_vault_view && !bridge::is_biometric_prompt_active(app) {
            self.lock_vault(app, false);
        }
    }

    fn lock_vault(&mut self, app: &AndroidApp, show_toast: bool) {
        vault_mgr::lock();
        self.pending_vault_import = None;
        bridge::set_secure_screen(app, false);
        if matches!(self.browser.current, NavTarget::Vault { .. }) {
            self.browser.history.retain(|t| !matches!(t, NavTarget::Vault { .. }));
            self.browser.current = NavTarget::BrowseHome;
            self.browser.select_mode = false;
            self.browser.selected.clear();
            self.browser.query.clear();
            self.content_scroller.reset();
            self.refresh_home();
            self.sync_watcher();
        }
        if show_toast {
            self.toast("Private Vault locked");
        }
    }

    fn open_or_unlock_vault(&mut self, app: &AndroidApp) {
        if !self.has_permission {
            self.toast("Allow All Files Access first");
            bridge::request_storage_permission(app);
            return;
        }
        if vault_mgr::is_unlocked() {
            if let Some(items) = self.pending_vault_import.take() {
                self.submit_vault_import(items, "/".into());
            } else {
                self.navigate(app, NavTarget::Vault { path: "/".into() });
            }
            return;
        }
        let root = self.primary_root();
        if !vault_mgr::vault_exists(&root) {
            self.dialog = Some(Dialog::VaultSetup {
                active_field: 0,
                pwd: String::new(),
                confirm: String::new(),
            });
            bridge::clear_text(app);
            bridge::show_keyboard(app, true);
        } else if bridge::has_vault_biometric(app) {
            bridge::unlock_vault_biometric(app);
        } else {
            self.dialog = Some(Dialog::VaultUnlock {
                pwd: String::new(),
                has_bio: false,
            });
            bridge::clear_text(app);
            bridge::show_keyboard(app, true);
        }
    }

    fn submit_vault_import(&mut self, items: Vec<Entry>, dest_vdir: String) {
        if items.is_empty() {
            return;
        }
        self.worker.submit(Job::VaultImport {
            items,
            dest_vdir,
            delete_source: true,
        });
    }

    pub fn on_vault_bio(&mut self, app: &AndroidApp, res: VaultBioResult) {
        match res {
            VaultBioResult::Enrolled => {
                self.toast("Fingerprint unlock enabled");
            }
            VaultBioResult::Unlocked(raw_key) => {
                self.dialog = None;
                bridge::show_keyboard(app, false);
                self.worker.submit(Job::VaultUnlockRawKey {
                    storage_root: self.primary_root(),
                    raw_key,
                });
            }
            VaultBioResult::UsePassword(msg) => {
                if !msg.is_empty() {
                    self.toast(msg);
                }
                self.dialog = Some(Dialog::VaultUnlock {
                    pwd: String::new(),
                    has_bio: bridge::has_vault_biometric(app),
                });
                bridge::clear_text(app);
                bridge::show_keyboard(app, true);
            }
            VaultBioResult::Cancelled(msg) => {
                if !msg.is_empty() {
                    self.toast(msg);
                }
                self.pending_vault_import = None;
            }
        }
    }

    fn local_roots(&self) -> Vec<String> {
        self.volumes.iter().map(|v| v.root_path.clone()).collect()
    }

    fn primary_root(&self) -> String {
        self.volumes.first().map_or_else(|| "/storage/emulated/0".into(), |v| v.root_path.clone())
    }

    fn save_settings(&self) {
        let _ = std::fs::write(self.data_dir.join("settings.txt"), self.settings.to_text());
    }

    fn save_favorites(&self) {
        let mut lines: Vec<&str> = self.browser.favorites.iter().map(String::as_str).collect();
        lines.sort();
        let _ = std::fs::write(self.data_dir.join("favorites.txt"), lines.join("\n"));
    }

    fn save_connections(&self) {
        let _ = files_vfs::save_connections(&self.data_dir, &self.connections);
    }

    fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + TOAST_DUR));
    }

    fn refresh_home(&mut self) {
        self.worker.submit(Job::ScanHome {
            roots: self.local_roots(),
            favorites: self.browser.favorites.clone(),
        });
    }

    fn navigate(&mut self, app: &AndroidApp, target: NavTarget) {
        self.close_sidebar(Instant::now());
        self.search_focused = false;
        self.refreshing = false;
        self.manual_refresh = false;
        bridge::show_keyboard(app, false);
        bridge::clear_text(app);
        bridge::set_secure_screen(app, matches!(target, NavTarget::Vault { .. }));
        self.browser.navigate(target);
        self.content_scroller.reset();
        self.reload_current();
        self.sync_watcher();
    }

    fn reload_current(&mut self) {
        match &self.browser.current {
            NavTarget::BrowseHome => {
                self.browser.loading = false;
                self.refreshing = false;
                self.refresh_home();
            }
            NavTarget::Settings => {
                self.browser.loading = false;
                self.refreshing = false;
            }
            target => {
                self.list_gen += 1;
                self.browser.loading = true;
                self.browser.error = None;
                self.worker.submit(Job::List {
                    gen_id: self.list_gen,
                    target: target.clone(),
                    roots: self.local_roots(),
                    favorites: self.browser.favorites.clone(),
                    connections: self.connections.clone(),
                });
            }
        }
    }

    fn reload_current_silent(&mut self) {
        match &self.browser.current {
            NavTarget::BrowseHome => self.refresh_home(),
            NavTarget::Settings => {}
            target => {
                self.list_gen += 1;
                self.refreshing = true;
                self.worker.submit(Job::List {
                    gen_id: self.list_gen,
                    target: target.clone(),
                    roots: self.local_roots(),
                    favorites: self.browser.favorites.clone(),
                    connections: self.connections.clone(),
                });
            }
        }
    }

    fn sync_watcher(&self) {
        if self.paused {
            self.watcher.watch(Vec::new());
            return;
        }
        let paths = match &self.browser.current {
            NavTarget::Directory { backend: BackendId::Local(_), path } => vec![path.clone()],
            NavTarget::Category(Category::Downloads) => self
                .local_roots()
                .into_iter()
                .flat_map(|r| [join_path(&r, "Download"), join_path(&r, "Downloads")])
                .collect(),
            NavTarget::Trash => vec![join_path(&self.primary_root(), ".files-rs-trash")],
            _ => Vec::new(),
        };
        self.watcher.watch(paths);
    }

    fn trigger_manual_refresh(&mut self, app: &AndroidApp) {
        self.volumes = bridge::storage_volumes(app);
        self.clear_thumb_failures = true;
        self.manual_refresh = true;
        self.refreshing = true;
        self.refresh_home();
        if self.browser.current != NavTarget::BrowseHome && self.browser.current != NavTarget::Settings {
            self.reload_current_silent();
        }
    }

    pub fn poll_worker(&mut self, app: &AndroidApp) -> bool {
        let mut changed = false;
        if self.watcher.take_dirty() {
            self.volumes = bridge::storage_volumes(app);
            self.reload_current_silent();
            self.refresh_home();
            changed = true;
        }
        let events = self.worker.drain_events();
        if events.is_empty() {
            return changed;
        }
        for ev in events {
            match ev {
                JobEvent::Listed { gen_id, target, result } => {
                    if gen_id != self.list_gen || target != self.browser.current {
                        continue;
                    }
                    self.refreshing = false;
                    if self.manual_refresh {
                        self.manual_refresh = false;
                        self.toast("Updated");
                    }
                    match result {
                        Ok(entries) => {
                            self.browser.set_entries(entries, self.settings.show_hidden, self.settings.sort, self.settings.sort_desc);
                        }
                        Err(e) => {
                            self.browser.loading = false;
                            self.browser.error = Some(e);
                        }
                    }
                }
                JobEvent::HomeScanned { stats, recent } => {
                    self.stats = stats;
                    self.recent = recent;
                    if self.manual_refresh && self.browser.current == NavTarget::BrowseHome {
                        self.manual_refresh = false;
                        self.refreshing = false;
                        self.toast("Updated");
                    }
                }
                JobEvent::VaultUnlocked { created, used_password } => {
                    self.dialog = None;
                    self.dialog_error = None;
                    bridge::show_keyboard(app, false);
                    if let Some(items) = self.pending_vault_import.take() {
                        self.submit_vault_import(items, "/".into());
                    } else {
                        self.navigate(app, NavTarget::Vault { path: "/".into() });
                    }
                    if created {
                        self.toast("Private Vault created");
                    } else {
                        self.toast("Private Vault unlocked");
                    }
                    if used_password && bridge::can_use_biometrics(app) && !bridge::has_vault_biometric(app) {
                        if let Some(mk) = vault_mgr::master_key_bytes() {
                            bridge::enroll_vault_biometric(app, &mk);
                        }
                    }
                }
                JobEvent::VaultAuthFailed(err) => {
                    self.dialog_error = Some(err.clone());
                    self.toast(err);
                    if matches!(self.dialog, Some(Dialog::VaultUnlock { .. } | Dialog::VaultSetup { .. } | Dialog::VaultChangePwd { .. })) {
                        bridge::show_keyboard(app, true);
                    }
                }
                JobEvent::OpDone { message, refresh } => {
                    self.toast(message);
                    if refresh {
                        self.volumes = bridge::storage_volumes(app);
                        self.reload_current_silent();
                        self.refresh_home();
                    }
                }
                JobEvent::OpFailed(err) => {
                    self.toast(err);
                }
            }
        }
        true
    }

    pub fn on_oauth_callback(&mut self, uri: &str) {
        // Extract access_token or code from `filesrs://oauth/callback#access_token=...` or `?code=...`
        if let Some(frag) = uri.split_once('#').map(|(_, f)| f).or_else(|| uri.split_once('?').map(|(_, q)| q)) {
            for pair in frag.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    if (k == "access_token" || k == "code") && !v.is_empty() {
                        if let Some(Dialog::AddConnection { fields, .. }) = self.dialog.as_mut() {
                            fields[5] = v.to_string();
                        }
                        self.toast("OAuth token received");
                        return;
                    }
                }
            }
        }
    }

    pub fn next_wake(&self, now: Instant) -> Option<Duration> {
        let toast = self.toast.as_ref().map(|(_, until)| until.saturating_duration_since(now));
        [self.press.next_wake(now), toast].into_iter().flatten().min()
    }

    pub fn tick(&mut self, app: &AndroidApp, now: Instant) -> bool {
        let mut redraw = false;
        if let Some((_, until)) = &self.toast
            && now >= *until
        {
            self.toast = None;
            redraw = true;
        }
        if self.press.fire(now)
            && let Some(idx) = self.press_entry.take()
            && let Some(entry) = self.browser.visible.get(idx).cloned()
        {
            bridge::buzz(app);
            self.dialog = Some(Dialog::ItemMenu(entry));
            self.pressed = None;
            redraw = true;
        }
        redraw
    }

    fn sidebar_progress(&self, now: Instant) -> f32 {
        match self.sidebar_slide {
            Some(s) if now < s.start + s.dur => {
                let t = (now - s.start).as_secs_f32() / s.dur.as_secs_f32();
                let e = 1.0 - (1.0 - t).powi(3);
                s.from + (s.to - s.from) * e
            }
            Some(s) => s.to,
            None => self.sidebar_shown,
        }
    }

    fn sidebar_open(&self) -> bool {
        self.sidebar_slide.map_or(self.sidebar_shown, |s| s.to) > 0.5
    }

    fn open_sidebar(&mut self, now: Instant) {
        let from = self.sidebar_progress(now);
        let dur = SIDEBAR_ANIM.mul_f32(self.settings.animations.factor());
        if dur.is_zero() {
            self.sidebar_shown = 1.0;
            self.sidebar_slide = None;
        } else {
            self.sidebar_slide = Some(Slide { from, to: 1.0, start: now, dur });
        }
    }

    fn close_sidebar(&mut self, now: Instant) {
        let from = self.sidebar_progress(now);
        let dur = SIDEBAR_ANIM.mul_f32(self.settings.animations.factor());
        if dur.is_zero() {
            self.sidebar_shown = 0.0;
            self.sidebar_slide = None;
        } else {
            self.sidebar_slide = Some(Slide { from, to: 0.0, start: now, dur });
        }
    }

    pub fn back(&mut self, app: &AndroidApp, now: Instant) -> bool {
        if self.dialog.is_some() {
            self.dialog = None;
            self.dialog_error = None;
            bridge::show_keyboard(app, false);
            return true;
        }
        if self.search_focused {
            self.search_focused = false;
            bridge::show_keyboard(app, false);
            if !self.browser.query.is_empty() {
                self.browser.query.clear();
                bridge::clear_text(app);
                self.browser.rebuild_visible(self.settings.show_hidden, self.settings.sort, self.settings.sort_desc);
            }
            return true;
        }
        if self.sidebar_open() {
            self.close_sidebar(now);
            return true;
        }
        if self.browser.select_mode {
            self.browser.select_mode = false;
            self.browser.selected.clear();
            return true;
        }
        if self.browser.go_up_or_back().is_some() {
            bridge::set_secure_screen(app, matches!(self.browser.current, NavTarget::Vault { .. }));
            self.refreshing = false;
            self.manual_refresh = false;
            self.content_scroller.reset();
            self.reload_current();
            self.sync_watcher();
            return true;
        }
        false
    }

    pub fn on_text(&mut self, text: &str) {
        if let Some(dialog) = self.dialog.as_mut() {
            self.dialog_error = None;
            match dialog {
                Dialog::TextInput { value, .. } => {
                    *value = text.to_string();
                }
                Dialog::AddConnection { active_field, fields, .. } => {
                    fields[*active_field] = text.to_string();
                }
                Dialog::VaultSetup { active_field, pwd, confirm } => {
                    if *active_field == 0 {
                        *pwd = text.to_string();
                    } else {
                        *confirm = text.to_string();
                    }
                }
                Dialog::VaultUnlock { pwd, .. } => {
                    *pwd = text.to_string();
                }
                Dialog::VaultChangePwd { active_field, old_pwd, new_pwd } => {
                    if *active_field == 0 {
                        *old_pwd = text.to_string();
                    } else {
                        *new_pwd = text.to_string();
                    }
                }
                _ => {}
            }
            return;
        }
        if self.search_focused {
            self.browser.query = text.to_string();
            self.browser.rebuild_visible(self.settings.show_hidden, self.settings.sort, self.settings.sort_desc);
            self.content_scroller.reset();
        }
    }

    pub fn on_ime_action(&mut self, app: &AndroidApp) {
        if let Some(dialog) = self.dialog.clone() {
            match dialog {
                Dialog::TextInput { value, kind, .. } => {
                    self.submit_text_input(app, &value, kind);
                }
                Dialog::AddConnection { active_field, fields, protocol, is_cloud } => {
                    if active_field + 1 < fields.len() {
                        let next = active_field + 1;
                        self.dialog = Some(Dialog::AddConnection { is_cloud, protocol, active_field: next, fields: fields.clone() });
                        bridge::set_text(app, &fields[next]);
                    } else {
                        self.submit_add_connection(app, protocol, &fields);
                    }
                }
                Dialog::VaultSetup { active_field, pwd, confirm } => {
                    if active_field == 0 {
                        self.dialog = Some(Dialog::VaultSetup { active_field: 1, pwd, confirm: confirm.clone() });
                        bridge::set_text(app, &confirm);
                    } else {
                        self.submit_vault_setup(app, &pwd, &confirm);
                    }
                }
                Dialog::VaultUnlock { pwd, .. } => {
                    self.submit_vault_unlock(app, &pwd);
                }
                Dialog::VaultChangePwd { active_field, old_pwd, new_pwd } => {
                    if active_field == 0 {
                        self.dialog = Some(Dialog::VaultChangePwd { active_field: 1, old_pwd, new_pwd: new_pwd.clone() });
                        bridge::set_text(app, &new_pwd);
                    } else {
                        self.submit_vault_change_pwd(app, &old_pwd, &new_pwd);
                    }
                }
                _ => {}
            }
        } else if self.search_focused {
            self.search_focused = false;
            bridge::show_keyboard(app, false);
        }
    }

    fn submit_vault_setup(&mut self, app: &AndroidApp, pwd: &str, confirm: &str) {
        if pwd.len() < 4 {
            let msg = "Password must be at least 4 characters";
            self.dialog_error = Some(msg.into());
            self.toast(msg);
            return;
        }
        if pwd != confirm {
            let msg = "Passwords do not match";
            self.dialog_error = Some(msg.into());
            self.toast(msg);
            return;
        }
        self.dialog = None;
        self.dialog_error = None;
        bridge::show_keyboard(app, false);
        self.toast("Creating encrypted Private Vault…");
        self.worker.submit(Job::VaultCreate {
            storage_root: self.primary_root(),
            password: pwd.to_string(),
        });
    }

    fn submit_vault_unlock(&mut self, app: &AndroidApp, pwd: &str) {
        if pwd.is_empty() {
            let msg = "Enter your vault password";
            self.dialog_error = Some(msg.into());
            self.toast(msg);
            return;
        }
        self.dialog_error = None;
        bridge::show_keyboard(app, false);
        self.toast("Unlocking Private Vault…");
        self.worker.submit(Job::VaultUnlockPassword {
            storage_root: self.primary_root(),
            password: pwd.to_string(),
        });
    }

    fn submit_vault_change_pwd(&mut self, app: &AndroidApp, old_pwd: &str, new_pwd: &str) {
        if new_pwd.len() < 4 {
            let msg = "New password must be at least 4 characters";
            self.dialog_error = Some(msg.into());
            self.toast(msg);
            return;
        }
        self.dialog = None;
        self.dialog_error = None;
        bridge::show_keyboard(app, false);
        self.toast("Updating vault password…");
        self.worker.submit(Job::VaultChangePassword {
            old_password: old_pwd.to_string(),
            new_password: new_pwd.to_string(),
        });
    }

    fn submit_text_input(&mut self, app: &AndroidApp, value: &str, kind: TextInputKind) {
        let name = value.trim();
        if name.is_empty() {
            return;
        }
        self.dialog = None;
        bridge::show_keyboard(app, false);
        match kind {
            TextInputKind::NewFolder => {
                if let NavTarget::Vault { path } = &self.browser.current {
                    self.worker.submit(Job::VaultMkdir {
                        parent: path.clone(),
                        name: name.to_string(),
                    });
                } else if let NavTarget::Directory { backend, path } = &self.browser.current {
                    self.worker.submit(Job::Mkdir {
                        backend: backend.clone(),
                        path: join_path(path, name),
                        connections: self.connections.clone(),
                    });
                } else {
                    let root = self.primary_root();
                    self.worker.submit(Job::Mkdir {
                        backend: BackendId::Local(root.clone()),
                        path: join_path(&root, name),
                        connections: self.connections.clone(),
                    });
                }
            }
            TextInputKind::Rename(entry) => {
                if let Some(vid) = vault_mgr::strip_vault_id(&entry.path) {
                    self.worker.submit(Job::VaultRename {
                        id: vid.to_string(),
                        new_name: name.to_string(),
                    });
                } else {
                    let backend = self.active_backend();
                    let parent = files_core::browser::parent_path(&entry.path).unwrap_or_default();
                    let new_path = join_path(&parent, name);
                    self.worker.submit(Job::Rename {
                        backend,
                        from: entry.path,
                        to: new_path,
                        connections: self.connections.clone(),
                    });
                }
            }
            TextInputKind::CompressZip { dest_dir, items } => {
                let fname = if name.to_ascii_lowercase().ends_with(".zip") {
                    name.to_string()
                } else {
                    format!("{name}.zip")
                };
                let dest_zip = join_path(&dest_dir, &fname);
                self.worker.submit(Job::CompressZip { items, dest_zip });
            }
        }
    }

    fn submit_add_connection(&mut self, app: &AndroidApp, protocol: Protocol, fields: &[String; 6]) {
        let host = fields[1].trim().to_string();
        if host.is_empty() && !matches!(protocol, Protocol::GoogleDrive | Protocol::OneDrive | Protocol::Dropbox) {
            self.toast("Host / URL is required");
            return;
        }
        let name = if fields[0].trim().is_empty() {
            if host.is_empty() { protocol.label().to_string() } else { host.clone() }
        } else {
            fields[0].trim().to_string()
        };
        let port = fields[2].trim().parse::<u16>().unwrap_or_else(|_| protocol.default_port());
        let id = format!("conn_{}", Instant::now().elapsed().as_nanos() ^ (self.connections.len() as u128 + 1));
        let cfg = ConnectionConfig {
            id: id.clone(),
            name,
            protocol,
            host,
            port,
            share_or_bucket: fields[3].trim().to_string(),
            username: fields[4].trim().to_string(),
            secret: fields[5].trim().to_string(),
            extra: if protocol == Protocol::S3 { "auto".into() } else { String::new() },
            tls: matches!(protocol, Protocol::WebDav | Protocol::GoogleDrive | Protocol::OneDrive | Protocol::Dropbox | Protocol::S3),
        };
        self.connections.push(cfg);
        self.save_connections();
        self.dialog = None;
        bridge::show_keyboard(app, false);
        self.navigate(app, NavTarget::Directory { backend: BackendId::Remote(id), path: "/".into() });
    }

    fn active_backend(&self) -> BackendId {
        match &self.browser.current {
            NavTarget::Directory { backend, .. } => backend.clone(),
            _ => BackendId::Local(self.primary_root()),
        }
    }

    fn title(&self) -> String {
        match &self.browser.current {
            NavTarget::BrowseHome => "Browse".into(),
            NavTarget::Category(c) => c.label().into(),
            NavTarget::Trash => "Trash".into(),
            NavTarget::Vault { path } => {
                let trimmed = path.trim_matches('/');
                if trimmed.is_empty() {
                    "Private Vault".into()
                } else {
                    trimmed.rsplit_once('/').map_or(trimmed, |(_, n)| n).to_string()
                }
            }
            NavTarget::Settings => "Files settings".into(),
            NavTarget::Archive { zip_path } => zip_path.rsplit_once('/').map_or(zip_path.clone(), |(_, n)| n.to_string()),
            NavTarget::Directory { backend, path } => {
                if let Some(seg) = path.trim_end_matches('/').rsplit_once('/').map(|(_, n)| n).filter(|n| !n.is_empty()) {
                    let is_root = match backend {
                        BackendId::Local(r) => path.trim_end_matches('/') == r.trim_end_matches('/'),
                        BackendId::Remote(_) => path.trim_matches('/').is_empty(),
                    };
                    if !is_root {
                        return seg.to_string();
                    }
                }
                match backend {
                    BackendId::Local(r) => self
                        .volumes
                        .iter()
                        .find(|v| v.root_path == *r)
                        .map_or_else(|| "Storage".into(), |v| v.name.clone()),
                    BackendId::Remote(id) => self
                        .connections
                        .iter()
                        .find(|c| c.id == *id)
                        .map_or_else(|| "Remote".into(), |c| c.name.clone()),
                }
            }
        }
    }

    // --- Touch Handling ---

    pub fn touch(&mut self, app: &AndroidApp, t: Touch) -> bool {
        let Some(m) = self.metrics else { return false };

        if self.dialog.is_some() {
            if t.kind == TouchKind::Up {
                self.tap_dialog(app, m, t.x, t.y);
            }
            return true;
        }

        let sb_vis = m.pinned_sidebar || self.sidebar_open();
        let sb_rect = (m.insets.left, m.insets.top, m.sidebar_w, m.screen_h - m.insets.top - m.insets.bottom);

        match t.kind {
            TouchKind::Down => {
                self.touch_down_pos = Some((t.x, t.y));
                self.in_sidebar_touch = sb_vis && inside(sb_rect, t.x, t.y);
                self.in_content_touch = !self.in_sidebar_touch && !self.sidebar_open() && inside(m.content, t.x, t.y);
                self.edge_open_armed = !m.pinned_sidebar && !self.sidebar_open() && t.x <= m.insets.left + 32.0 * m.d;
                if self.in_sidebar_touch {
                    self.sidebar_scroller.touch_down(t.x, t.y, t.t);
                } else if self.in_content_touch {
                    self.content_scroller.touch_down(t.x, t.y, t.t);
                }
                self.pressed = self.hit_test(m, t.x, t.y, t.t);
                if let Some(Hit::EntryRow(i)) = self.pressed {
                    self.press.down(t.x, t.y, t.t);
                    self.press_entry = Some(i);
                } else {
                    self.press.cancel();
                    self.press_entry = None;
                }
            }
            TouchKind::Move => {
                self.press.moved(t.x, t.y);
                if !m.pinned_sidebar
                    && let Some((sx, sy)) = self.touch_down_pos
                {
                    let dx = t.x - sx;
                    let dy = t.y - sy;
                    if self.edge_open_armed && dx > 28.0 * m.d && dx > dy.abs() * 1.3 {
                        self.edge_open_armed = false;
                        if self.in_content_touch {
                            self.content_scroller.touch_cancel(t.t);
                            self.in_content_touch = false;
                        }
                        self.pressed = None;
                        self.press.cancel();
                        self.press_entry = None;
                        self.open_sidebar(t.t);
                        return true;
                    }
                    if self.in_sidebar_touch && dx < -36.0 * m.d && dx.abs() > dy.abs() * 1.3 {
                        self.sidebar_scroller.touch_cancel(t.t);
                        self.in_sidebar_touch = false;
                        self.pressed = None;
                        self.close_sidebar(t.t);
                        return true;
                    }
                }
                if self.in_sidebar_touch {
                    self.sidebar_scroller.touch_move(t.x, t.y, t.t);
                    if self.sidebar_scroller.moved() {
                        self.pressed = None;
                    }
                } else if self.in_content_touch {
                    self.content_scroller.touch_move(t.x, t.y, t.t);
                    if self.content_scroller.moved() {
                        self.pressed = None;
                        self.press.cancel();
                    }
                } else if let Some((sx, sy)) = self.touch_down_pos
                    && (t.x - sx).hypot(t.y - sy) > 20.0 * m.d
                {
                    self.pressed = None;
                }
            }
            TouchKind::Cancel => {
                self.press.cancel();
                self.press_entry = None;
                self.sidebar_scroller.touch_cancel(t.t);
                self.content_scroller.touch_cancel(t.t);
                self.pressed = None;
                self.in_sidebar_touch = false;
                self.in_content_touch = false;
                self.touch_down_pos = None;
                self.edge_open_armed = false;
            }
            TouchKind::Up => {
                self.press.up();
                self.press_entry = None;
                let was_sb = self.in_sidebar_touch;
                let was_content = self.in_content_touch;
                self.in_sidebar_touch = false;
                self.in_content_touch = false;
                let down_pos = self.touch_down_pos.take();
                self.edge_open_armed = false;
                let pressed = self.pressed.take();
                let is_tap = if was_sb {
                    matches!(self.sidebar_scroller.touch_up(t.x, t.y, t.t), ListGesture::Tap { .. })
                } else if was_content {
                    match self.content_scroller.touch_up(t.x, t.y, t.t) {
                        ListGesture::Tap { .. } => true,
                        ListGesture::PullDown { dy } => {
                            if dy >= PULL_REFRESH_DP * m.d && self.browser.current != NavTarget::Settings {
                                bridge::buzz(app);
                                self.trigger_manual_refresh(app);
                            }
                            false
                        }
                        ListGesture::Scroll => false,
                    }
                } else {
                    down_pos.is_none_or(|(sx, sy)| (t.x - sx).hypot(t.y - sy) <= 24.0 * m.d)
                };
                if is_tap {
                    let now_hit = self.hit_test(m, t.x, t.y, t.t);
                    if now_hit == Some(Hit::OverlayOutside) {
                        self.close_sidebar(t.t);
                    } else if let Some(h) = now_hit
                        && pressed.as_ref() == Some(&h)
                    {
                        self.activate_hit(app, h, t.t);
                    }
                }
            }
        }
        true
    }

    fn hit_test(&self, m: LayoutMetrics, x: f32, y: f32, now: Instant) -> Option<Hit> {
        let d = m.d;
        // Slide-out sidebar on portrait captures touches first.
        let sb_rect = (m.insets.left, m.insets.top, m.sidebar_w, m.screen_h - m.insets.top - m.insets.bottom);
        if !m.pinned_sidebar && self.sidebar_open() {
            if !inside(sb_rect, x, y) {
                return Some(Hit::OverlayOutside);
            }
            return self.hit_sidebar(sb_rect, x, y, now);
        }
        if m.pinned_sidebar && inside(sb_rect, x, y) {
            return self.hit_sidebar(sb_rect, x, y, now);
        }

        // Header
        if inside(m.header, x, y) {
            if self.browser.select_mode {
                let (hx, _, hw, _) = m.header;
                if x < hx + 56.0 * d {
                    return Some(Hit::SelClose);
                }
                let rx = hx + hw;
                if x >= rx - 58.0 * d {
                    return Some(Hit::SelDelete);
                }
                if x >= rx - 118.0 * d {
                    return Some(Hit::SelShare);
                }
                if x >= rx - 178.0 * d {
                    return Some(Hit::SelMove);
                }
                if x >= rx - 238.0 * d {
                    return Some(Hit::SelCopy);
                }
                return None;
            }
            if x < m.header.0 + 68.0 * d {
                return Some(Hit::HeaderLeft);
            }
            if x >= m.header.0 + m.header.2 - 92.0 * d {
                return Some(Hit::HeaderRight);
            }
            return None;
        }

        // Search bar
        if m.search_bar.3 > 0.0 && inside(m.search_bar, x, y) {
            if !self.browser.query.is_empty() && x >= m.search_bar.0 + m.search_bar.2 - 48.0 * d {
                return Some(Hit::SearchClear);
            }
            return Some(Hit::SearchField);
        }

        // Transfer bar
        if m.transfer_bar.3 > 0.0 && inside(m.transfer_bar, x, y) && x >= m.transfer_bar.0 + m.transfer_bar.2 - 56.0 * d {
            return Some(Hit::TransferCancel);
        }

        // Clipboard bar
        if m.clipboard_bar.3 > 0.0 && inside(m.clipboard_bar, x, y) {
            let rx = m.clipboard_bar.0 + m.clipboard_bar.2;
            if x >= rx - 76.0 * d {
                return Some(Hit::ClipCancel);
            }
            if x >= rx - 176.0 * d {
                return Some(Hit::ClipPaste);
            }
            return None;
        }

        // Bottom bar
        if m.bottom_bar.3 > 0.0 && inside(m.bottom_bar, x, y) {
            let part = m.bottom_bar.2 / 4.0;
            return match (((x - m.bottom_bar.0) / part) as usize).min(3) {
                0 => Some(Hit::BottomNew),
                1 => Some(Hit::BottomSelect),
                2 => Some(Hit::BottomView),
                _ => Some(Hit::BottomSort),
            };
        }

        if !inside(m.content, x, y) {
            return None;
        }
        let scroll = self.content_scroller.offset(now);
        let ly = y - m.content.1 + scroll;
        let lx = x - m.content.0;

        match &self.browser.current {
            NavTarget::Settings => {
                let row = ((ly - 12.0 * d) / (68.0 * d)).floor() as isize;
                if row >= 0 && (row as usize) < 7 {
                    Some(Hit::SettingRow(row as usize))
                } else {
                    None
                }
            }
            NavTarget::BrowseHome => self.hit_browse_home(m, lx, ly),
            _ => {
                let count = self.browser.visible.len();
                match self.settings.view {
                    ViewMode::List => {
                        let i = (ly / m.row_h).floor() as isize;
                        if i < 0 || i as usize >= count {
                            return None;
                        }
                        let idx = i as usize;
                        if lx >= m.content.2 - 44.0 * d {
                            Some(Hit::EntryMenu(idx))
                        } else if lx >= m.content.2 - 88.0 * d {
                            Some(Hit::EntryCheck(idx))
                        } else {
                            Some(Hit::EntryRow(idx))
                        }
                    }
                    ViewMode::Grid => {
                        for i in 0..count {
                            let r = m.grid_rect(i, scroll);
                            if inside(r, x, y) {
                                if x >= r.0 + r.2 - 34.0 * d && y <= r.1 + 34.0 * d {
                                    return Some(Hit::EntryCheck(i));
                                }
                                return Some(Hit::EntryRow(i));
                            }
                        }
                        None
                    }
                }
            }
        }
    }

    fn hit_browse_home(&self, m: LayoutMetrics, lx: f32, ly: f32) -> Option<Hit> {
        let d = m.d;
        let mut cy = 12.0 * d;
        if !self.has_permission {
            let bh = 62.0 * d;
            if ly >= cy && ly < cy + bh {
                return Some(Hit::PermBanner);
            }
            cy += bh + 12.0 * d;
        }
        let card_h = 74.0 * d;
        if ly >= cy && ly < cy + card_h {
            return Some(Hit::HomeStorageCard);
        }
        cy += card_h + 10.0 * d;

        // Private Vault card
        let vault_h = 58.0 * d;
        if ly >= cy && ly < cy + vault_h {
            return Some(Hit::HomeVaultCard);
        }
        cy += vault_h + 18.0 * d;

        // CATEGORIES section header (28dp) + 2-column grid of 8 categories (4 rows of 62dp + 8dp gap)
        cy += 28.0 * d;
        let pad = 12.0 * d;
        let gap = 8.0 * d;
        let col_w = (m.content.2 - 2.0 * pad - gap) / 2.0;
        let cell_h = 60.0 * d;
        for (i, &cat) in Category::GRID.iter().enumerate() {
            let col = i % 2;
            let row = i / 2;
            let rx = pad + col as f32 * (col_w + gap);
            let ry = cy + row as f32 * (cell_h + gap);
            if lx >= rx && lx < rx + col_w && ly >= ry && ly < ry + cell_h {
                return Some(Hit::HomeCategory(cat));
            }
        }
        cy += 4.0 * (cell_h + gap) + 12.0 * d;

        // Large files banner
        let lf_h = 56.0 * d;
        if ly >= cy && ly < cy + lf_h {
            return Some(Hit::HomeLargeFiles);
        }
        cy += lf_h + 18.0 * d;

        // RECENT header (28dp) + rows
        cy += 28.0 * d;
        let rh = 60.0 * d;
        for i in 0..self.recent.len() {
            let ry = cy + i as f32 * rh;
            if ly >= ry && ly < ry + rh {
                return Some(Hit::HomeRecent(i));
            }
        }
        None
    }

    fn hit_sidebar(&self, sb: R4, x: f32, y: f32, now: Instant) -> Option<Hit> {
        let d = self.density;
        let header_h = 56.0 * d;
        if y < sb.1 + header_h {
            return None;
        }
        let ly = y - (sb.1 + header_h) + self.sidebar_scroller.offset(now);
        let row_h = 48.0 * d;
        let sec_h = 32.0 * d;
        let mut cy = 8.0 * d;

        // Browse & Categories
        if ly >= cy && ly < cy + row_h {
            return Some(Hit::SideBrowse);
        }
        cy += row_h + 10.0 * d;

        // STORAGE section
        cy += sec_h;
        for i in 0..self.volumes.len() {
            if ly >= cy && ly < cy + row_h {
                return Some(Hit::SideVolume(i));
            }
            cy += row_h;
        }
        if ly >= cy && ly < cy + row_h {
            return Some(Hit::SideVault);
        }
        cy += row_h;
        if ly >= cy && ly < cy + row_h {
            return Some(Hit::SideTrash);
        }
        cy += row_h + 10.0 * d;

        // SHARES section header with + button
        if ly >= cy && ly < cy + sec_h && x >= sb.0 + sb.2 - 56.0 * d {
            return Some(Hit::SideAddShare);
        }
        cy += sec_h;
        let shares: Vec<usize> = self.connections.iter().enumerate().filter(|(_, c)| !c.protocol.is_cloud()).map(|(i, _)| i).collect();
        if shares.is_empty() {
            if ly >= cy && ly < cy + row_h {
                return Some(Hit::SideAddShare);
            }
            cy += row_h;
        } else {
            for i in shares {
                if ly >= cy && ly < cy + row_h {
                    return Some(Hit::SideShare(i));
                }
                cy += row_h;
            }
        }
        cy += 10.0 * d;

        // CLOUD DRIVES section header with + button
        if ly >= cy && ly < cy + sec_h && x >= sb.0 + sb.2 - 56.0 * d {
            return Some(Hit::SideAddCloud);
        }
        cy += sec_h;
        let clouds: Vec<usize> = self.connections.iter().enumerate().filter(|(_, c)| c.protocol.is_cloud()).map(|(i, _)| i).collect();
        if clouds.is_empty() {
            if ly >= cy && ly < cy + row_h {
                return Some(Hit::SideAddCloud);
            }
            cy += row_h;
        } else {
            for i in clouds {
                if ly >= cy && ly < cy + row_h {
                    return Some(Hit::SideCloud(i));
                }
                cy += row_h;
            }
        }
        cy += 12.0 * d;

        // Settings
        if ly >= cy && ly < cy + row_h {
            return Some(Hit::SideSettings);
        }
        None
    }

    fn activate_hit(&mut self, app: &AndroidApp, hit: Hit, now: Instant) {
        match hit {
            Hit::HeaderLeft => {
                let pinned = self.metrics.is_some_and(|m| m.pinned_sidebar);
                let at_top_level = matches!(self.browser.current, NavTarget::BrowseHome)
                    || matches!(&self.browser.current, NavTarget::Directory { backend: BackendId::Local(r), path } if r.trim_end_matches('/') == path.trim_end_matches('/'))
                    || matches!(&self.browser.current, NavTarget::Directory { backend: BackendId::Remote(_), path } if path.trim_matches('/').is_empty());
                if !pinned && at_top_level {
                    self.open_sidebar(now);
                } else if !self.back(app, now) && !pinned {
                    self.open_sidebar(now);
                }
            }
            Hit::HeaderRight => {
                if matches!(self.browser.current, NavTarget::Vault { .. }) {
                    self.lock_vault(app, true);
                } else if let NavTarget::Archive { zip_path } = &self.browser.current {
                    let archive_path = zip_path.clone();
                    let dest_dir = archive_extract_dir(&archive_path);
                    self.toast("Extracting archive…");
                    self.worker.submit(Job::ExtractArchive { archive_path, dest_dir });
                } else if self.browser.current == NavTarget::Trash {
                    self.worker.submit(Job::EmptyTrash { local_root: self.primary_root() });
                } else if self.browser.current != NavTarget::Settings {
                    self.navigate(app, NavTarget::Settings);
                }
            }
            Hit::SelClose => {
                self.browser.select_mode = false;
                self.browser.selected.clear();
            }
            Hit::SelCopy => {
                if matches!(self.browser.current, NavTarget::Vault { .. }) {
                    let ids: Vec<String> = self
                        .browser
                        .selected_entries()
                        .into_iter()
                        .filter_map(|e| vault_mgr::strip_vault_id(&e.path).map(String::from))
                        .collect();
                    self.browser.select_mode = false;
                    self.browser.selected.clear();
                    if !ids.is_empty() {
                        let fb = join_path(&self.primary_root(), "Download");
                        self.worker.submit(Job::VaultExport { ids, fallback_dir: fb, remove_from_vault: true });
                    }
                } else {
                    let n = self.browser.stage_clipboard(ClipMode::Copy, self.active_backend());
                    self.toast(format!("{n} item(s) copied — pick destination & Paste"));
                }
            }
            Hit::SelMove => {
                if matches!(self.browser.current, NavTarget::Vault { .. }) {
                    return;
                }
                let n = self.browser.stage_clipboard(ClipMode::Move, self.active_backend());
                self.toast(format!("{n} item(s) cut — pick destination & Paste"));
            }
            Hit::SelShare => {
                if matches!(self.browser.current, NavTarget::Vault { .. }) {
                    return;
                }
                let paths: Vec<String> = self.browser.selected_entries().into_iter().filter(|e| !e.is_dir).map(|e| e.path).collect();
                if paths.is_empty() || !bridge::share_files(app, &paths) {
                    self.toast("Select local files to share");
                }
                self.browser.select_mode = false;
                self.browser.selected.clear();
            }
            Hit::SelDelete => {
                let items = self.browser.selected_entries();
                self.browser.select_mode = false;
                self.browser.selected.clear();
                if matches!(self.browser.current, NavTarget::Vault { .. }) {
                    let ids: Vec<String> = items
                        .into_iter()
                        .filter_map(|e| vault_mgr::strip_vault_id(&e.path).map(String::from))
                        .collect();
                    if !ids.is_empty() {
                        self.worker.submit(Job::VaultDelete { ids });
                    }
                    return;
                }
                let backend = self.active_backend();
                let use_trash = self.browser.current != NavTarget::Trash && matches!(backend, BackendId::Local(_));
                self.worker.submit(Job::Delete {
                    backend,
                    items,
                    use_trash,
                    local_root: self.primary_root(),
                    connections: self.connections.clone(),
                });
            }
            Hit::SearchField => {
                self.search_focused = true;
                bridge::set_text(app, &self.browser.query);
                bridge::show_keyboard(app, true);
            }
            Hit::SearchClear => {
                self.browser.query.clear();
                bridge::clear_text(app);
                self.browser.rebuild_visible(self.settings.show_hidden, self.settings.sort, self.settings.sort_desc);
            }
            Hit::TransferCancel => {
                self.worker.cancel_transfer();
                self.toast("Cancelling transfer…");
            }
            Hit::ClipCancel => {
                self.browser.clipboard = None;
            }
            Hit::ClipPaste => {
                let Some(clip) = self.browser.clipboard.take() else { return };
                if let NavTarget::Vault { path } = &self.browser.current {
                    if matches!(clip.source, BackendId::Local(_)) {
                        self.worker.submit(Job::VaultImport {
                            items: clip.items,
                            dest_vdir: path.clone(),
                            delete_source: clip.mode == ClipMode::Move,
                        });
                    } else {
                        self.browser.clipboard = Some(clip);
                        self.toast("Only local files can be moved into Private Vault");
                    }
                    return;
                }
                let (dst, dst_dir) = match &self.browser.current {
                    NavTarget::Directory { backend, path } => (backend.clone(), path.clone()),
                    _ => {
                        self.browser.clipboard = Some(clip);
                        self.toast("Open a destination folder first");
                        return;
                    }
                };
                self.worker.submit(Job::Transfer {
                    src: clip.source,
                    dst,
                    dst_dir,
                    items: clip.items,
                    delete_source: clip.mode == ClipMode::Move,
                    connections: self.connections.clone(),
                });
            }
            Hit::BottomNew => {
                if self.browser.select_mode
                    && !matches!(self.browser.current, NavTarget::Vault { .. } | NavTarget::Trash)
                    && matches!(self.active_backend(), BackendId::Local(_))
                {
                    let items = self.browser.selected_entries();
                    self.browser.select_mode = false;
                    self.browser.selected.clear();
                    if !items.is_empty() {
                        if vault_mgr::is_unlocked() {
                            self.submit_vault_import(items, "/".into());
                        } else {
                            self.pending_vault_import = Some(items);
                            self.open_or_unlock_vault(app);
                        }
                    }
                } else {
                    self.dialog = Some(Dialog::NewMenu);
                }
            }
            Hit::BottomSelect => {
                if self.browser.select_mode {
                    self.browser.select_mode = false;
                    self.browser.selected.clear();
                } else if !self.browser.visible.is_empty() {
                    self.browser.select_all();
                } else {
                    self.toast("Open a folder to select files");
                }
            }
            Hit::BottomView => {
                if self.browser.select_mode
                    && !matches!(self.browser.current, NavTarget::Vault { .. } | NavTarget::Trash | NavTarget::Archive { .. })
                    && matches!(self.active_backend(), BackendId::Local(_))
                {
                    let items = self.browser.selected_entries();
                    self.browser.select_mode = false;
                    self.browser.selected.clear();
                    if !items.is_empty() {
                        self.prompt_compress_zip(app, items);
                    }
                } else {
                    self.settings.view = self.settings.view.toggle();
                    self.save_settings();
                    self.content_scroller.reset();
                }
            }
            Hit::BottomSort => {
                self.dialog = Some(Dialog::SortMenu);
            }
            Hit::PermBanner => bridge::request_storage_permission(app),
            Hit::HomeStorageCard => {
                let root = self.primary_root();
                self.navigate(app, NavTarget::Directory { backend: BackendId::Local(root.clone()), path: root });
            }
            Hit::HomeVaultCard => self.open_or_unlock_vault(app),
            Hit::HomeCategory(c) => self.navigate(app, NavTarget::Category(c)),
            Hit::HomeLargeFiles => self.navigate(app, NavTarget::Category(Category::LargeFiles)),
            Hit::HomeRecent(i) => {
                if let Some(entry) = self.recent.get(i).cloned() {
                    self.open_entry(app, entry);
                }
            }
            Hit::EntryRow(i) => {
                if let Some(entry) = self.browser.visible.get(i).cloned() {
                    if self.browser.select_mode {
                        self.browser.toggle_select(&entry.path);
                    } else {
                        self.open_entry(app, entry);
                    }
                }
            }
            Hit::EntryCheck(i) => {
                if let Some(entry) = self.browser.visible.get(i) {
                    let p = entry.path.clone();
                    self.browser.toggle_select(&p);
                }
            }
            Hit::EntryMenu(i) => {
                if let Some(entry) = self.browser.visible.get(i).cloned() {
                    self.dialog = Some(Dialog::ItemMenu(entry));
                }
            }
            Hit::SideBrowse => self.navigate(app, NavTarget::BrowseHome),
            Hit::SideVolume(i) => {
                if let Some(v) = self.volumes.get(i).cloned() {
                    self.navigate(app, NavTarget::Directory { backend: BackendId::Local(v.root_path.clone()), path: v.root_path });
                }
            }
            Hit::SideVault => {
                self.close_sidebar(now);
                self.open_or_unlock_vault(app);
            }
            Hit::SideTrash => self.navigate(app, NavTarget::Trash),
            Hit::SideAddShare => {
                self.close_sidebar(now);
                self.open_add_connection(app, false, Protocol::Smb);
            }
            Hit::SideShare(i) => {
                if let Some(c) = self.connections.get(i).cloned() {
                    self.navigate(app, NavTarget::Directory { backend: BackendId::Remote(c.id), path: "/".into() });
                }
            }
            Hit::SideAddCloud => {
                self.close_sidebar(now);
                self.open_add_connection(app, true, Protocol::GoogleDrive);
            }
            Hit::SideCloud(i) => {
                if let Some(c) = self.connections.get(i).cloned() {
                    self.navigate(app, NavTarget::Directory { backend: BackendId::Remote(c.id), path: "/".into() });
                }
            }
            Hit::SideSettings => self.navigate(app, NavTarget::Settings),
            Hit::SettingRow(idx) => {
                match idx {
                    0 => {
                        self.settings.accent = self.settings.accent.next();
                        holo::set_accent(self.settings.accent.rgb());
                    }
                    1 => self.settings.show_hidden = !self.settings.show_hidden,
                    2 => self.settings.thumbnails = !self.settings.thumbnails,
                    3 => self.settings.glow = !self.settings.glow,
                    4 => self.settings.animations = self.settings.animations.next(),
                    5 => bridge::request_storage_permission(app),
                    6 => update::tapped(app),
                    _ => {}
                }
                self.save_settings();
            }
            Hit::OverlayOutside => self.close_sidebar(now),
        }
    }

    fn open_entry(&mut self, app: &AndroidApp, entry: Entry) {
        if let Some(vid) = vault_mgr::strip_vault_id(&entry.path) {
            if entry.is_dir {
                if let Some(vp) = vault_mgr::virtual_path_for_id(vid) {
                    self.navigate(app, NavTarget::Vault { path: vp });
                }
                return;
            }
            self.external_vault_view = true;
            let ok = if matches!(entry.kind, EntryKind::Video | EntryKind::Audio) {
                if let Some((url, mime)) = vault_mgr::register_http_stream(vid) {
                    bridge::open_vault_url(app, &url, &mime)
                } else {
                    false
                }
            } else {
                bridge::open_vault_pipe(app, vid, &entry.name, &entry.mime)
            };
            if !ok {
                self.external_vault_view = false;
                self.toast("No app found to open this vault file");
            }
            return;
        }
        if entry.is_dir {
            let backend = self.active_backend();
            self.navigate(app, NavTarget::Directory { backend, path: entry.path });
            return;
        }
        if files_vfs::local::is_supported_archive(&entry.name) && matches!(self.active_backend(), BackendId::Local(_)) {
            self.navigate(app, NavTarget::Archive { zip_path: entry.path });
            return;
        }
        if matches!(self.active_backend(), BackendId::Local(_)) {
            if !bridge::open_file(app, &entry.path) {
                self.toast("No app found to open this file");
            }
        } else {
            self.dialog = Some(Dialog::ItemMenu(entry));
        }
    }

    fn prompt_compress_zip(&mut self, app: &AndroidApp, items: Vec<Entry>) {
        if items.is_empty() {
            return;
        }
        let dest_dir = match &self.browser.current {
            NavTarget::Directory { backend: BackendId::Local(_), path } => path.clone(),
            _ => files_core::browser::parent_path(&items[0].path).unwrap_or_else(|| self.primary_root()),
        };
        let default_name = if items.len() == 1 {
            let base = items[0].name.rsplit_once('.').map_or(items[0].name.as_str(), |(s, _)| s);
            format!("{base}.zip")
        } else {
            "Archive.zip".into()
        };
        self.dialog = Some(Dialog::TextInput {
            title: "COMPRESS TO ZIP".into(),
            value: default_name.clone(),
            kind: TextInputKind::CompressZip { dest_dir, items },
        });
        bridge::set_text(app, &default_name);
        bridge::show_keyboard(app, true);
    }

    fn open_add_connection(&mut self, app: &AndroidApp, is_cloud: bool, protocol: Protocol) {
        let port = protocol.default_port().to_string();
        let fields = [String::new(), String::new(), port, String::new(), String::new(), String::new()];
        self.dialog = Some(Dialog::AddConnection { is_cloud, protocol, active_field: 1, fields });
        bridge::set_text(app, "");
        bridge::show_keyboard(app, true);
    }

    fn dialog_rect(&self, m: LayoutMetrics) -> R4 {
        let d = m.d;
        let w = (320.0 * d).min(m.screen_w - 32.0 * d);
        let h = match &self.dialog {
            Some(Dialog::NewMenu) => {
                let rows = if matches!(self.browser.current, NavTarget::Vault { .. }) { 2 } else { 3 };
                rows as f32 * 52.0 * d + 2.0 * d
            }
            Some(Dialog::SortMenu) => 50.0 * d + (SortBy::ALL.len() as f32 + 1.0) * 48.0 * d + 2.0 * d,
            Some(Dialog::ItemMenu(e)) => {
                let rows = if matches!(self.browser.current, NavTarget::Vault { .. }) {
                    4
                } else if self.browser.current == NavTarget::Trash {
                    3
                } else {
                    let is_local = matches!(self.active_backend(), BackendId::Local(_));
                    let is_arc = is_local && files_vfs::local::is_supported_archive(&e.name);
                    // Open, Copy, Move, Rename, Fav, [Move to Vault, Compress to ZIP], [Extract], Delete
                    6 + (if is_local { 2 } else { 0 }) + usize::from(is_arc)
                };
                56.0 * d + rows as f32 * 48.0 * d + 2.0 * d
            }
            Some(Dialog::TextInput { .. }) => 168.0 * d,
            Some(Dialog::AddConnection { .. }) => 430.0 * d,
            Some(Dialog::ConfirmDeleteConn(_)) => 140.0 * d,
            Some(Dialog::VaultSetup { .. }) => if self.dialog_error.is_some() { 252.0 * d } else { 232.0 * d },
            Some(Dialog::VaultUnlock { has_bio, .. }) => {
                let base = if *has_bio { 222.0 } else { 174.0 };
                (base + if self.dialog_error.is_some() { 20.0 } else { 0.0 }) * d
            }
            Some(Dialog::VaultChangePwd { .. }) => if self.dialog_error.is_some() { 252.0 * d } else { 232.0 * d },
            None => 0.0,
        };
        let top_anchored = matches!(
            self.dialog,
            Some(
                Dialog::AddConnection { .. }
                    | Dialog::TextInput { .. }
                    | Dialog::VaultSetup { .. }
                    | Dialog::VaultUnlock { .. }
                    | Dialog::VaultChangePwd { .. }
            )
        );
        let y = if top_anchored {
            m.insets.top + 12.0 * d
        } else {
            ((m.screen_h - h) / 2.0).max(m.insets.top + 12.0 * d)
        };
        ((m.screen_w - w) / 2.0, y, w, h)
    }

    fn tap_dialog(&mut self, app: &AndroidApp, m: LayoutMetrics, x: f32, y: f32) {
        let r = self.dialog_rect(m);
        let d = m.d;
        if !inside(r, x, y) {
            self.dialog = None;
            self.dialog_error = None;
            bridge::show_keyboard(app, false);
            return;
        }
        let Some(dlg) = self.dialog.clone() else { return };
        match dlg {
            Dialog::NewMenu => {
                let row = ((y - r.1) / (52.0 * d)).floor() as usize;
                self.dialog = None;
                if matches!(self.browser.current, NavTarget::Vault { .. }) {
                    if row == 0 {
                        self.dialog = Some(Dialog::TextInput {
                            title: "NEW VAULT FOLDER".into(),
                            value: String::new(),
                            kind: TextInputKind::NewFolder,
                        });
                        bridge::clear_text(app);
                        bridge::show_keyboard(app, true);
                    } else {
                        self.dialog = Some(Dialog::VaultChangePwd {
                            active_field: 0,
                            old_pwd: String::new(),
                            new_pwd: String::new(),
                        });
                        bridge::clear_text(app);
                        bridge::show_keyboard(app, true);
                    }
                    return;
                }
                match row {
                    0 => {
                        self.dialog = Some(Dialog::TextInput {
                            title: "NEW FOLDER".into(),
                            value: String::new(),
                            kind: TextInputKind::NewFolder,
                        });
                        bridge::clear_text(app);
                        bridge::show_keyboard(app, true);
                    }
                    1 => self.open_add_connection(app, false, Protocol::Smb),
                    _ => self.open_add_connection(app, true, Protocol::GoogleDrive),
                }
            }
            Dialog::SortMenu => {
                let ry = y - (r.1 + 50.0 * d);
                if ry < 0.0 {
                    return;
                }
                let row = (ry / (48.0 * d)).floor() as usize;
                if row < SortBy::ALL.len() {
                    let chosen = SortBy::ALL[row];
                    if self.settings.sort == chosen {
                        self.settings.sort_desc = !self.settings.sort_desc;
                    } else {
                        self.settings.sort = chosen;
                        self.settings.sort_desc = false;
                    }
                    self.save_settings();
                    self.browser.rebuild_visible(self.settings.show_hidden, self.settings.sort, self.settings.sort_desc);
                    self.content_scroller.reset();
                    self.dialog = None;
                    self.toast(format!("Sorted by {} ({})", self.settings.sort.label(), self.settings.sort.order_label(self.settings.sort_desc)));
                } else if row == SortBy::ALL.len() {
                    self.settings.sort_desc = !self.settings.sort_desc;
                    self.save_settings();
                    self.browser.rebuild_visible(self.settings.show_hidden, self.settings.sort, self.settings.sort_desc);
                    self.content_scroller.reset();
                }
            }
            Dialog::ItemMenu(entry) => {
                let ry = y - (r.1 + 56.0 * d);
                if ry < 0.0 {
                    return;
                }
                let row = (ry / (48.0 * d)).floor() as usize;
                self.dialog = None;
                if matches!(self.browser.current, NavTarget::Vault { .. }) {
                    let Some(vid) = vault_mgr::strip_vault_id(&entry.path).map(String::from) else {
                        return;
                    };
                    match row {
                        0 => self.open_entry(app, entry),
                        1 => {
                            let fb = join_path(&self.primary_root(), "Download");
                            self.worker.submit(Job::VaultExport {
                                ids: vec![vid],
                                fallback_dir: fb,
                                remove_from_vault: true,
                            });
                        }
                        2 => {
                            let initial = entry.name.clone();
                            self.dialog = Some(Dialog::TextInput {
                                title: "RENAME".into(),
                                value: initial.clone(),
                                kind: TextInputKind::Rename(entry),
                            });
                            bridge::set_text(app, &initial);
                            bridge::show_keyboard(app, true);
                        }
                        _ => {
                            self.worker.submit(Job::VaultDelete { ids: vec![vid] });
                        }
                    }
                    return;
                }
                if self.browser.current == NavTarget::Trash {
                    match row {
                        0 => self.worker.submit(Job::RestoreTrash { local_root: self.primary_root(), path: entry.path }),
                        1 => self.worker.submit(Job::Delete {
                            backend: BackendId::Local(self.primary_root()),
                            items: vec![entry],
                            use_trash: false,
                            local_root: self.primary_root(),
                            connections: self.connections.clone(),
                        }),
                        _ => {}
                    }
                    return;
                }
                let is_local = matches!(self.active_backend(), BackendId::Local(_));
                let is_arc = is_local && files_vfs::local::is_supported_archive(&entry.name);
                let mut cur = 0usize;
                if row == cur {
                    self.open_entry(app, entry);
                    return;
                }
                cur += 1;
                if row == cur {
                    self.browser.clipboard = Some(files_core::model::Clipboard {
                        mode: ClipMode::Copy,
                        source: self.active_backend(),
                        items: vec![entry],
                    });
                    self.toast("Copied — navigate & Paste");
                    return;
                }
                cur += 1;
                if row == cur {
                    self.browser.clipboard = Some(files_core::model::Clipboard {
                        mode: ClipMode::Move,
                        source: self.active_backend(),
                        items: vec![entry],
                    });
                    self.toast("Cut — navigate & Paste");
                    return;
                }
                cur += 1;
                if row == cur {
                    let initial = entry.name.clone();
                    self.dialog = Some(Dialog::TextInput {
                        title: "RENAME".into(),
                        value: initial.clone(),
                        kind: TextInputKind::Rename(entry),
                    });
                    bridge::set_text(app, &initial);
                    bridge::show_keyboard(app, true);
                    return;
                }
                cur += 1;
                if row == cur {
                    let added = self.browser.toggle_favorite(&entry.path);
                    self.save_favorites();
                    self.refresh_home();
                    if self.browser.current == NavTarget::Category(Category::Favorites) {
                        self.reload_current_silent();
                    }
                    self.toast(if added { "Added to Favorites" } else { "Removed from Favorites" });
                    return;
                }
                cur += 1;
                if is_local {
                    if row == cur {
                        if vault_mgr::is_unlocked() {
                            self.submit_vault_import(vec![entry], "/".into());
                        } else {
                            self.pending_vault_import = Some(vec![entry]);
                            self.open_or_unlock_vault(app);
                        }
                        return;
                    }
                    cur += 1;
                    if row == cur {
                        self.prompt_compress_zip(app, vec![entry]);
                        return;
                    }
                    cur += 1;
                }
                if is_arc {
                    if row == cur {
                        let dest_dir = archive_extract_dir(&entry.path);
                        self.toast("Extracting archive…");
                        self.worker.submit(Job::ExtractArchive { archive_path: entry.path, dest_dir });
                        return;
                    }
                    cur += 1;
                }
                let _ = cur;
                let backend = self.active_backend();
                let use_trash = matches!(backend, BackendId::Local(_));
                self.worker.submit(Job::Delete {
                    backend,
                    items: vec![entry],
                    use_trash,
                    local_root: self.primary_root(),
                    connections: self.connections.clone(),
                });
            }
            Dialog::TextInput { value, kind, .. } => {
                if y >= r.1 + r.3 - 50.0 * d {
                    if x >= r.0 + r.2 / 2.0 {
                        self.submit_text_input(app, &value, kind);
                    } else {
                        self.dialog = None;
                        bridge::show_keyboard(app, false);
                    }
                }
            }
            Dialog::AddConnection { is_cloud, protocol, mut active_field, mut fields } => {
                let protos = if is_cloud { Protocol::CLOUDS } else { Protocol::SHARES };
                let py = r.1 + 42.0 * d;
                // Protocol selector pills
                if y >= py && y < py + 34.0 * d {
                    let idx = (((x - (r.0 + 12.0 * d)) / ((r.2 - 24.0 * d) / 4.0)).floor() as usize).min(3);
                    let np = protos[idx];
                    fields[2] = np.default_port().to_string();
                    self.dialog = Some(Dialog::AddConnection { is_cloud, protocol: np, active_field, fields });
                    return;
                }
                // Footer buttons
                if y >= r.1 + r.3 - 50.0 * d {
                    if x >= r.0 + r.2 / 2.0 {
                        self.submit_add_connection(app, protocol, &fields);
                    } else {
                        self.dialog = None;
                        bridge::show_keyboard(app, false);
                    }
                    return;
                }
                // Field selection (6 rows, 46dp each starting at r.1 + 88dp)
                let fy = y - (r.1 + 88.0 * d);
                if fy >= 0.0 {
                    let fidx = (fy / (46.0 * d)).floor() as usize;
                    if fidx < 6 {
                        active_field = fidx;
                        let cur = fields[active_field].clone();
                        self.dialog = Some(Dialog::AddConnection { is_cloud, protocol, active_field, fields });
                        bridge::set_text(app, &cur);
                        bridge::show_keyboard(app, true);
                    }
                }
            }
            Dialog::ConfirmDeleteConn(id) => {
                if y >= r.1 + r.3 - 50.0 * d {
                    if x >= r.0 + r.2 / 2.0 {
                        self.connections.retain(|c| c.id != id);
                        self.save_connections();
                        self.toast("Connection removed");
                    }
                    self.dialog = None;
                }
            }
            Dialog::VaultSetup { active_field: _, pwd, confirm } => {
                if y >= r.1 + r.3 - 50.0 * d {
                    if x >= r.0 + r.2 / 2.0 {
                        self.submit_vault_setup(app, &pwd, &confirm);
                    } else {
                        self.dialog = None;
                        self.pending_vault_import = None;
                        bridge::show_keyboard(app, false);
                    }
                } else if y >= r.1 + 48.0 * d && y < r.1 + 110.0 * d {
                    self.dialog = Some(Dialog::VaultSetup { active_field: 0, pwd: pwd.clone(), confirm });
                    bridge::set_text(app, &pwd);
                    bridge::show_keyboard(app, true);
                } else if y >= r.1 + 110.0 * d && y < r.1 + 172.0 * d {
                    self.dialog = Some(Dialog::VaultSetup { active_field: 1, pwd, confirm: confirm.clone() });
                    bridge::set_text(app, &confirm);
                    bridge::show_keyboard(app, true);
                }
            }
            Dialog::VaultUnlock { pwd, has_bio } => {
                if y >= r.1 + r.3 - 50.0 * d {
                    if x >= r.0 + r.2 / 2.0 {
                        self.submit_vault_unlock(app, &pwd);
                    } else {
                        self.dialog = None;
                        self.pending_vault_import = None;
                        bridge::show_keyboard(app, false);
                    }
                } else if has_bio && y >= r.1 + 116.0 * d && y < r.1 + 162.0 * d {
                    self.dialog = None;
                    bridge::show_keyboard(app, false);
                    bridge::unlock_vault_biometric(app);
                } else {
                    bridge::show_keyboard(app, true);
                }
            }
            Dialog::VaultChangePwd { active_field: _, old_pwd, new_pwd } => {
                if y >= r.1 + r.3 - 50.0 * d {
                    if x >= r.0 + r.2 / 2.0 {
                        self.submit_vault_change_pwd(app, &old_pwd, &new_pwd);
                    } else {
                        self.dialog = None;
                        bridge::show_keyboard(app, false);
                    }
                } else if y >= r.1 + 48.0 * d && y < r.1 + 110.0 * d {
                    self.dialog = Some(Dialog::VaultChangePwd { active_field: 0, old_pwd: old_pwd.clone(), new_pwd });
                    bridge::set_text(app, &old_pwd);
                    bridge::show_keyboard(app, true);
                } else if y >= r.1 + 110.0 * d && y < r.1 + 172.0 * d {
                    self.dialog = Some(Dialog::VaultChangePwd { active_field: 1, old_pwd, new_pwd: new_pwd.clone() });
                    bridge::set_text(app, &new_pwd);
                    bridge::show_keyboard(app, true);
                }
            }
        }
    }

    // --- Drawing (Single GPU Batch!) ---

    pub fn draw(
        &mut self,
        gl: &glow::Context,
        r: &mut Renderer,
        batch: &mut Batch,
        thumbs: &mut ThumbLoader,
        screen: (i32, i32),
        insets: Insets,
        now: Instant,
    ) -> bool {
        let transfer = self.worker.transfer_progress();
        let is_settings = self.browser.current == NavTarget::Settings;
        let has_path = !is_settings && self.browser.current != NavTarget::BrowseHome;
        let has_search = !is_settings && self.browser.current != NavTarget::BrowseHome;
        let has_transfer = transfer.is_some();
        let has_clip = self.browser.clipboard.is_some() && !is_settings;
        let has_bottom = !is_settings;

        let m = LayoutMetrics::compute(
            screen.0 as f32,
            screen.1 as f32,
            self.density,
            insets,
            has_path,
            has_search,
            has_transfer,
            has_clip,
            has_bottom,
        );
        self.metrics = Some(m);
        let d = m.d;
        let accent = Rgba::hex(holo::accent());
        let white = Rgba::hex(WHITE);
        let quiet = Rgba::hex(TEXT_QUIET);

        // Pure black Holo canvas.
        batch.rect(Rect::new(0.0, 0.0, m.screen_w, m.screen_h), Rgba::hex(BLACK), 0.0);

        // Main content area first (clipped conceptually by covering header/bottom bars afterwards).
        self.draw_content(gl, r, batch, thumbs, m, now);

        // Cover overflow above & below content.
        batch.rect(Rect::new(m.main_x, 0.0, m.main_w, m.content.1), Rgba::hex(BLACK), 0.0);
        batch.rect(Rect::new(m.main_x, m.content.1 + m.content.3, m.main_w, m.screen_h - (m.content.1 + m.content.3)), Rgba::hex(BLACK), 0.0);

        // Header / Contextual Selection Bar
        self.draw_header(gl, r, batch, m);

        // Path / Breadcrumb Bar
        if m.path_bar.3 > 0.0 {
            let (px, py, pw, ph) = m.path_bar;
            batch.rect(Rect::new(px, py, pw, ph), Rgba::hex(0x0A0A0A), 0.0);
            batch.rect(Rect::new(px, py + ph - 1.0 * d, pw, 1.0 * d), Rgba::hex(0x222222), 0.0);
            let label = match &self.browser.current {
                NavTarget::Directory { path, .. } => path.clone(),
                NavTarget::Category(c) => format!("Category › {}", c.label()),
                NavTarget::Trash => "Local Trash (tap item to restore)".into(),
                NavTarget::Vault { path } => format!("Encrypted Vault › {path}"),
                NavTarget::Archive { zip_path } => {
                    let kind = if zip_path.to_ascii_lowercase().ends_with(".rar") { "RAR" } else { "ZIP" };
                    format!("{kind} › {zip_path}")
                }
                _ => String::new(),
            };
            let em = 12.0 * d;
            r.text(gl, batch, &label, px + 14.0 * d, py + ph / 2.0 + r.ascent(em) / 2.0 - 1.0 * d, em, pw - 90.0 * d, quiet, Weight::Regular);
            let cnt = format!("{} items", self.browser.visible.len());
            let cw = r.measure(&cnt, 11.0 * d, 80.0 * d, Weight::Regular);
            r.text(gl, batch, &cnt, px + pw - cw - 14.0 * d, py + ph / 2.0 + r.ascent(11.0 * d) / 2.0 - 1.0 * d, 11.0 * d, 80.0 * d, Rgba::hex(PLACEHOLDER), Weight::Regular);
        }

        // Search bar
        if m.search_bar.3 > 0.0 {
            let (sx, sy, sw, sh) = m.search_bar;
            let pad = 12.0 * d;
            holo::magnifier(batch, sx + pad + 11.0 * d, sy + sh / 2.0, d, Rgba::hex(PLACEHOLDER));
            let em = 16.0 * d;
            let tx = sx + pad + 32.0 * d;
            let baseline = sy + sh / 2.0 + r.ascent(em) / 2.0 - 1.0 * d;
            let max_w = sw - 2.0 * pad - 64.0 * d;
            let typed_w = if self.browser.query.is_empty() {
                r.text(gl, batch, "Search files", tx, baseline, em, max_w, Rgba::hex(PLACEHOLDER), Weight::Light);
                0.0
            } else {
                r.text(gl, batch, &self.browser.query, tx, baseline, em, max_w, white, Weight::Light)
            };
            if self.search_focused {
                batch.rect(Rect::new(tx + typed_w + 1.0 * d, sy + 12.0 * d, 2.0 * d, sh - 24.0 * d), accent, 0.0);
            }
            if !self.browser.query.is_empty() {
                r.text(gl, batch, "\u{00D7}", sx + sw - pad - 22.0 * d, baseline, 20.0 * d, 24.0 * d, quiet, Weight::Light);
            }
            batch.rect(Rect::new(sx + pad, sy + sh - 4.0 * d, sw - 2.0 * pad, 2.0 * d), accent, 0.0);
        }

        // Live Transfer Progress Bar
        if let Some(tr) = &transfer
            && m.transfer_bar.3 > 0.0
        {
            let (tx, ty, tw, th) = m.transfer_bar;
            batch.rect(Rect::new(tx, ty, tw, th), Rgba::hex(BAR), 0.0);
            batch.rect(Rect::new(tx, ty + th - 1.0 * d, tw, 1.0 * d), Rgba::hex(DIVIDER), 0.0);
            let em = 12.5 * d;
            r.text(gl, batch, &tr.label, tx + 14.0 * d, ty + 18.0 * d, em, tw - 96.0 * d, white, Weight::Regular);
            let pct = format!("{}%", (tr.fraction() * 100.0).round() as u32);
            r.text(gl, batch, &pct, tx + tw - 82.0 * d, ty + 18.0 * d, em, 40.0 * d, quiet, Weight::Medium);
            r.text(gl, batch, "\u{00D7}", tx + tw - 32.0 * d, ty + 20.0 * d, 18.0 * d, 24.0 * d, quiet, Weight::Light);
            batch.rect(Rect::new(tx + 14.0 * d, ty + th - 10.0 * d, tw - 28.0 * d, 3.0 * d), Rgba::hex(ROW_LINE), 0.0);
            batch.rect(Rect::new(tx + 14.0 * d, ty + th - 10.0 * d, (tw - 28.0 * d) * tr.fraction(), 3.0 * d), accent, 0.0);
        }

        // Clipboard Bar
        if let Some(clip) = &self.browser.clipboard
            && m.clipboard_bar.3 > 0.0
        {
            let (cx, cy, cw, ch) = m.clipboard_bar;
            batch.rect(Rect::new(cx, cy, cw, ch), Rgba::hex(BAR), 0.0);
            batch.rect(Rect::new(cx, cy, cw, 1.0 * d), Rgba::hex(DIVIDER), 0.0);
            let verb = if clip.mode == ClipMode::Copy { "copied" } else { "cut" };
            let txt = format!("{} item(s) {verb}", clip.items.len());
            r.text(gl, batch, &txt, cx + 14.0 * d, cy + 22.0 * d, 13.5 * d, cw - 190.0 * d, white, Weight::Medium);
            r.text(gl, batch, "Pick any storage / share / cloud", cx + 14.0 * d, cy + 40.0 * d, 11.0 * d, cw - 190.0 * d, quiet, Weight::Regular);
            let base = cy + ch / 2.0 + r.ascent(12.0 * d) / 2.0 - 1.0 * d;
            r.text_spaced(gl, batch, "PASTE HERE", cx + cw - 172.0 * d, base, 12.0 * d, 0.5 * d, 92.0 * d, accent, Weight::Bold);
            r.text_spaced(gl, batch, "CANCEL", cx + cw - 72.0 * d, base, 12.0 * d, 0.5 * d, 64.0 * d, quiet, Weight::Medium);
        }

        // Bottom Bar
        if m.bottom_bar.3 > 0.0 {
            let (bx, by, bw, bh) = m.bottom_bar;
            batch.rect(Rect::new(bx, by, bw, bh), Rgba::hex(BAR), 0.0);
            batch.rect(Rect::new(bx, by, bw, 1.0 * d), Rgba::hex(DIVIDER), 0.0);
            let view_lbl = if self.settings.view == ViewMode::List { "GRID" } else { "LIST" };
            let can_local_sel = self.browser.select_mode
                && !matches!(self.browser.current, NavTarget::Vault { .. } | NavTarget::Trash | NavTarget::Archive { .. })
                && matches!(self.active_backend(), BackendId::Local(_));
            let first_lbl = if can_local_sel { "+ VAULT" } else { "+ NEW" };
            let third_lbl = if can_local_sel { "ZIP" } else { view_lbl };
            let labels = [first_lbl, "SELECT", third_lbl, "SORT"];
            let part = bw / 4.0;
            let em = 12.0 * d;
            let base = by + bh / 2.0 + r.ascent(em) / 2.0 - 1.0 * d;
            for (i, lbl) in labels.iter().enumerate() {
                let lx = bx + i as f32 * part;
                if i > 0 {
                    batch.rect(Rect::new(lx, by + 12.0 * d, 1.0 * d, bh - 24.0 * d), Rgba::hex(ROW_LINE), 0.0);
                }
                let col = if ((i == 0 || i == 2) && can_local_sel) || (i == 1 && self.browser.select_mode) { accent } else { white };
                let tw = r.measure_spaced(lbl, em, 0.5 * d, Weight::Medium);
                r.text_spaced(gl, batch, lbl, lx + (part - tw) / 2.0, base, em, 0.5 * d, part - 8.0 * d, col, Weight::Medium);
            }
        }

        // Sidebar (pinned on wide screens, animated slide-out on portrait phones)
        let sp = self.sidebar_progress(now);
        if let Some(s) = self.sidebar_slide
            && now >= s.start + s.dur
        {
            self.sidebar_shown = s.to;
            self.sidebar_slide = None;
        }
        if m.pinned_sidebar {
            let sb = (m.insets.left, m.insets.top, m.sidebar_w, m.screen_h - m.insets.top - m.insets.bottom);
            self.draw_sidebar(gl, r, batch, sb, now);
        } else if sp > 0.0 {
            batch.rect(Rect::new(0.0, 0.0, m.screen_w, m.screen_h), Rgba::hex(BLACK).with_alpha(0.65 * sp), 0.0);
            let sx = m.insets.left - (1.0 - sp) * m.sidebar_w;
            let sb = (sx, m.insets.top, m.sidebar_w, m.screen_h - m.insets.top - m.insets.bottom);
            self.draw_sidebar(gl, r, batch, sb, now);
        }

        // Dialog overlays
        if self.dialog.is_some() {
            self.draw_dialog(gl, r, batch, m);
        }

        // Toast (positioned cleanly below keyboard-input dialogs so soft keyboard never hides it!)
        if let Some((msg, _)) = &self.toast {
            let em = 13.0 * d;
            let tw = r.measure(msg, em, m.screen_w - 64.0 * d, Weight::Regular);
            let bw = tw + 28.0 * d;
            let bh = 36.0 * d;
            let bx = (m.screen_w - bw) / 2.0;
            let has_kb_dialog = matches!(
                self.dialog,
                Some(
                    Dialog::AddConnection { .. }
                        | Dialog::TextInput { .. }
                        | Dialog::VaultSetup { .. }
                        | Dialog::VaultUnlock { .. }
                        | Dialog::VaultChangePwd { .. }
                )
            );
            let by = if has_kb_dialog {
                let dr = self.dialog_rect(m);
                (dr.1 + dr.3 + 12.0 * d).min(m.screen_h * 0.52)
            } else {
                m.screen_h - m.insets.bottom - 72.0 * d
            };
            let is_err = self.dialog_error.is_some();
            batch.rect(Rect::new(bx, by, bw, bh), Rgba::hex(POPUP_BG), 2.0 * d);
            batch.outline(
                Rect::new(bx, by, bw, bh),
                if is_err { Rgba::hex(0xFF6B6B) } else { Rgba::hex(POPUP_BORDER) },
                2.0 * d,
                1.2 * d,
            );
            r.text(
                gl,
                batch,
                msg,
                bx + 14.0 * d,
                by + bh / 2.0 + r.ascent(em) / 2.0 - 1.0 * d,
                em,
                tw + 2.0,
                if is_err { Rgba::hex(0xFF8A8A) } else { white },
                Weight::Regular,
            );
        }

        self.sidebar_slide.is_some_and(|s| now < s.start + s.dur)
            || self.content_scroller.animating(now)
            || self.content_scroller.moved()
            || self.sidebar_scroller.animating(now)
            || self.sidebar_scroller.moved()
    }

    fn draw_header(&self, gl: &glow::Context, r: &mut Renderer, batch: &mut Batch, m: LayoutMetrics) {
        let d = m.d;
        let (hx, hy, hw, hh) = m.header;
        let accent = Rgba::hex(holo::accent());
        let white = Rgba::hex(WHITE);
        let quiet = Rgba::hex(TEXT_QUIET);

        batch.rect(Rect::new(hx, hy, hw, hh), Rgba::hex(BAR), 0.0);
        if self.browser.select_mode {
            batch.rect(Rect::new(hx, hy + hh - 2.0 * d, hw, 2.0 * d), accent, 0.0);
            let cy = hy + hh / 2.0;
            r.text(gl, batch, "\u{00D7}", hx + 18.0 * d, cy + r.ascent(22.0 * d) / 2.0 - 1.0 * d, 22.0 * d, 28.0 * d, white, Weight::Light);
            let txt = format!("{} selected", self.browser.selected.len());
            r.text(gl, batch, &txt, hx + 52.0 * d, cy + r.ascent(17.0 * d) / 2.0 - 1.0 * d, 17.0 * d, hw - 280.0 * d, white, Weight::Medium);
            let base = cy + r.ascent(12.0 * d) / 2.0 - 1.0 * d;
            if matches!(self.browser.current, NavTarget::Vault { .. }) {
                r.text_spaced(gl, batch, "RESTORE", hx + hw - 230.0 * d, base, 12.0 * d, 0.5 * d, 92.0 * d, accent, Weight::Bold);
                r.text_spaced(gl, batch, "DEL", hx + hw - 52.0 * d, base, 12.0 * d, 0.5 * d, 44.0 * d, Rgba::hex(0xFF6B6B), Weight::Bold);
            } else {
                r.text_spaced(gl, batch, "COPY", hx + hw - 230.0 * d, base, 12.0 * d, 0.5 * d, 56.0 * d, accent, Weight::Bold);
                r.text_spaced(gl, batch, "MOVE", hx + hw - 172.0 * d, base, 12.0 * d, 0.5 * d, 56.0 * d, white, Weight::Medium);
                r.text_spaced(gl, batch, "SHARE", hx + hw - 114.0 * d, base, 12.0 * d, 0.5 * d, 56.0 * d, white, Weight::Medium);
                r.text_spaced(gl, batch, "DEL", hx + hw - 52.0 * d, base, 12.0 * d, 0.5 * d, 44.0 * d, Rgba::hex(0xFF6B6B), Weight::Bold);
            }
            return;
        }

        batch.rect(Rect::new(hx, hy + hh - 1.0 * d, hw, 1.0 * d), Rgba::hex(DIVIDER), 0.0);
        let cy = hy + hh / 2.0;
        let show_hamburger = !m.pinned_sidebar
            && (self.browser.current == NavTarget::BrowseHome
                || matches!(&self.browser.current, NavTarget::Directory { backend: BackendId::Local(rt), path } if rt.trim_end_matches('/') == path.trim_end_matches('/'))
                || matches!(&self.browser.current, NavTarget::Directory { backend: BackendId::Remote(_), path } if path.trim_matches('/').is_empty()));

        let mut tx = hx + 16.0 * d;
        if show_hamburger {
            for row in -1..=1 {
                batch.rect(Rect::new(hx + 16.0 * d, cy + row as f32 * 5.5 * d - 1.0 * d, 18.0 * d, 2.0 * d), white, 0.0);
            }
            tx = hx + 52.0 * d;
        } else if self.browser.current != NavTarget::BrowseHome {
            holo::stroke(batch, (hx + 24.0 * d, cy - 7.0 * d), (hx + 17.0 * d, cy), 2.0 * d, white);
            holo::stroke(batch, (hx + 17.0 * d, cy), (hx + 24.0 * d, cy + 7.0 * d), 2.0 * d, white);
            tx = hx + 46.0 * d;
        }

        let title = self.title();
        let em = 19.0 * d;
        r.text(gl, batch, &title, tx, cy + r.ascent(em) / 2.0 - 1.0 * d, em, hw - (tx - hx) - 96.0 * d, white, Weight::Regular);

        let in_vault = matches!(self.browser.current, NavTarget::Vault { .. });
        let in_archive = matches!(self.browser.current, NavTarget::Archive { .. });
        let right_lbl = if in_vault {
            "LOCK"
        } else if in_archive {
            "EXTRACT"
        } else if self.browser.current == NavTarget::Trash {
            "EMPTY"
        } else if self.browser.current == NavTarget::Settings {
            ""
        } else {
            "SETTINGS"
        };
        if !right_lbl.is_empty() {
            let em = 11.5 * d;
            let rw = r.measure_spaced(right_lbl, em, 0.5 * d, Weight::Medium);
            let highlight = in_vault || in_archive;
            let rcol = if highlight { accent } else { quiet };
            r.text_spaced(gl, batch, right_lbl, hx + hw - rw - 14.0 * d, cy + r.ascent(em) / 2.0 - 1.0 * d, em, 0.5 * d, 84.0 * d, rcol, if highlight { Weight::Bold } else { Weight::Medium });
        }
    }

    fn draw_sidebar(&mut self, gl: &glow::Context, r: &mut Renderer, batch: &mut Batch, sb: R4, now: Instant) {
        let d = self.density;
        let (sx, sy, sw, sh) = sb;
        let accent = Rgba::hex(holo::accent());
        let white = Rgba::hex(WHITE);
        let quiet = Rgba::hex(TEXT_QUIET);

        batch.rect(Rect::new(sx, sy, sw, sh), Rgba::hex(SIDEBAR_BG), 0.0);
        batch.rect(Rect::new(sx + sw - 1.0 * d, sy, 1.0 * d, sh), Rgba::hex(DIVIDER), 0.0);

        let header_h = 56.0 * d;
        let scroll = self.sidebar_scroller.offset(now);
        let row_h = 48.0 * d;
        let sec_h = 32.0 * d;
        let mut cy = sy + header_h + 8.0 * d - scroll;

        let draw_row = |r: &mut Renderer, batch: &mut Batch, y: f32, title: &str, sub: &str, badge: &str, active: bool| {
            if y + row_h < sy + header_h || y > sy + sh {
                return;
            }
            if active {
                batch.rect(Rect::new(sx, y, sw - 1.0 * d, row_h), accent.with_alpha(0.18), 0.0);
                batch.rect(Rect::new(sx, y, 3.0 * d, row_h), accent, 0.0);
            }
            let max_w = sw - 28.0 * d - if badge.is_empty() { 0.0 } else { 46.0 * d };
            if sub.is_empty() {
                r.text(gl, batch, title, sx + 14.0 * d, y + row_h / 2.0 + r.ascent(14.5 * d) / 2.0 - 1.0 * d, 14.5 * d, max_w, white, Weight::Regular);
            } else {
                r.text(gl, batch, title, sx + 14.0 * d, y + 21.0 * d, 14.0 * d, max_w, white, Weight::Regular);
                r.text(gl, batch, sub, sx + 14.0 * d, y + 38.0 * d, 11.0 * d, max_w, quiet, Weight::Regular);
            }
            if !badge.is_empty() {
                let bw = r.measure(badge, 10.0 * d, 42.0 * d, Weight::Medium);
                r.text(gl, batch, badge, sx + sw - bw - 14.0 * d, y + row_h / 2.0 + r.ascent(10.0 * d) / 2.0 - 1.0 * d, 10.0 * d, 42.0 * d, accent, Weight::Medium);
            }
        };

        let draw_sec = |r: &mut Renderer, batch: &mut Batch, y: f32, title: &str, plus: bool| {
            if y + sec_h < sy + header_h || y > sy + sh {
                return;
            }
            r.text_spaced(gl, batch, title, sx + 14.0 * d, y + 21.0 * d, 11.5 * d, 0.6 * d, sw - 54.0 * d, accent, Weight::Bold);
            if plus {
                r.text(gl, batch, "+", sx + sw - 28.0 * d, y + 22.0 * d, 18.0 * d, 20.0 * d, accent, Weight::Medium);
            }
            batch.rect(Rect::new(sx + 12.0 * d, y + sec_h - 1.0 * d, sw - 24.0 * d, 1.0 * d), accent.with_alpha(0.6), 0.0);
        };

        draw_row(r, batch, cy, "Browse & Categories", "Downloads, Media, Recent", "", self.browser.current == NavTarget::BrowseHome);
        cy += row_h + 10.0 * d;

        draw_sec(r, batch, cy, "STORAGE", false);
        cy += sec_h;
        for v in &self.volumes {
            let sub = if v.total_bytes > 0 {
                format!("{} / {}", format_bytes(v.used_bytes), format_bytes(v.total_bytes))
            } else {
                v.root_path.clone()
            };
            let pct = if v.total_bytes > 0 { format!("{}%", (v.used_ratio() * 100.0).round() as u32) } else { String::new() };
            let active = matches!(&self.browser.current, NavTarget::Directory { backend: BackendId::Local(p), .. } if *p == v.root_path);
            draw_row(r, batch, cy, &v.name, &sub, &pct, active);
            cy += row_h;
        }
        let vault_unlocked = vault_mgr::is_unlocked();
        let vault_badge = if vault_unlocked { "OPEN" } else { "LOCK" };
        let vault_sub = if vault_unlocked {
            format!("Unlocked · {} item(s)", vault_mgr::entry_count())
        } else {
            "Encrypted · Fingerprint / Password".into()
        };
        draw_row(
            r,
            batch,
            cy,
            "Private Vault",
            &vault_sub,
            vault_badge,
            matches!(self.browser.current, NavTarget::Vault { .. }),
        );
        cy += row_h;
        draw_row(r, batch, cy, "Trash", "Deleted local items", "", self.browser.current == NavTarget::Trash);
        cy += row_h + 10.0 * d;

        draw_sec(r, batch, cy, "SHARES (LAN)", true);
        cy += sec_h;
        let shares: Vec<&ConnectionConfig> = self.connections.iter().filter(|c| !c.protocol.is_cloud()).collect();
        if shares.is_empty() {
            draw_row(r, batch, cy, "+ Add LAN share", "SMB2/3, SFTP, WebDAV, FTP", "", false);
            cy += row_h;
        } else {
            for c in shares {
                let active = matches!(&self.browser.current, NavTarget::Directory { backend: BackendId::Remote(id), .. } if *id == c.id);
                draw_row(r, batch, cy, &c.name, &c.subtitle(), c.protocol.badge(), active);
                cy += row_h;
            }
        }
        cy += 10.0 * d;

        draw_sec(r, batch, cy, "CLOUD DRIVES", true);
        cy += sec_h;
        let clouds: Vec<&ConnectionConfig> = self.connections.iter().filter(|c| c.protocol.is_cloud()).collect();
        if clouds.is_empty() {
            draw_row(r, batch, cy, "+ Connect cloud drive", "Drive, OneDrive, Dropbox, S3", "", false);
            cy += row_h;
        } else {
            for c in clouds {
                let active = matches!(&self.browser.current, NavTarget::Directory { backend: BackendId::Remote(id), .. } if *id == c.id);
                draw_row(r, batch, cy, &c.name, &c.subtitle(), c.protocol.badge(), active);
                cy += row_h;
            }
        }
        cy += 12.0 * d;

        batch.rect(Rect::new(sx + 12.0 * d, cy - 4.0 * d, sw - 24.0 * d, 1.0 * d), Rgba::hex(ROW_LINE), 0.0);
        draw_row(r, batch, cy, "Settings", "Holo accent, hidden files", "", self.browser.current == NavTarget::Settings);
        cy += row_h + 16.0 * d;

        let content_h = (cy + scroll) - (sy + header_h);
        self.sidebar_scroller.set_bounds(content_h - (sh - header_h));

        // Sidebar Header (drawn on top so scrolled items clip under it)
        batch.rect(Rect::new(sx, sy, sw - 1.0 * d, header_h), Rgba::hex(BAR), 0.0);
        batch.rect(Rect::new(sx, sy + header_h - 1.0 * d, sw - 1.0 * d, 1.0 * d), Rgba::hex(DIVIDER), 0.0);
        let sq = 28.0 * d;
        batch.rect(Rect::new(sx + 14.0 * d, sy + (header_h - sq) / 2.0, sq, sq), accent, 3.0 * d);
        batch.rect(Rect::new(sx + 19.0 * d, sy + header_h / 2.0 - 5.0 * d, 18.0 * d, 11.0 * d), white, 1.0 * d);
        r.text(gl, batch, "Files", sx + 52.0 * d, sy + header_h / 2.0 + r.ascent(18.0 * d) / 2.0 - 1.0 * d, 18.0 * d, sw - 108.0 * d, white, Weight::Regular);
        r.text(gl, batch, "RUST", sx + sw - 46.0 * d, sy + header_h / 2.0 + r.ascent(10.0 * d) / 2.0 - 1.0 * d, 10.0 * d, 38.0 * d, Rgba::hex(PLACEHOLDER), Weight::Medium);
    }

    fn draw_content(&mut self, gl: &glow::Context, r: &mut Renderer, batch: &mut Batch, thumbs: &mut ThumbLoader, m: LayoutMetrics, now: Instant) {
        let d = m.d;
        let scroll = self.content_scroller.offset(now);
        let accent = Rgba::hex(holo::accent());
        let white = Rgba::hex(WHITE);
        let quiet = Rgba::hex(TEXT_QUIET);

        match &self.browser.current {
            NavTarget::Settings => {
                self.content_scroller.set_bounds(7.0 * 68.0 * d + 40.0 * d - m.content.3);
                let rows: [(&str, String, Option<bool>); 7] = [
                    ("Accent colour", self.settings.accent.name().into(), None),
                    ("Show hidden files", "Display dotfiles and system folders".into(), Some(self.settings.show_hidden)),
                    ("Image thumbnails", "Decode image previews off-thread into GPU atlas".into(), Some(self.settings.thumbnails)),
                    ("Scrolling glow", "Holo edge glow at the ends of lists".into(), Some(self.settings.glow)),
                    ("Animations", self.settings.animations.name().into(), None),
                    ("All files access", if self.has_permission { "Granted".into() } else { "Tap to allow full storage access".into() }, None),
                    ("Check for updates", update::line("files-rs"), None),
                ];
                let mut cy = m.content.1 + 12.0 * d - scroll;
                for (i, (title, sub, tick)) in rows.iter().enumerate() {
                    let rh = 68.0 * d;
                    if cy + rh >= m.content.1 && cy <= m.content.1 + m.content.3 {
                        if self.pressed == Some(Hit::SettingRow(i)) {
                            batch.rect(Rect::new(m.content.0, cy, m.content.2, rh), accent.with_alpha(0.25), 0.0);
                        }
                        let max_w = m.content.2 - 32.0 * d - if tick.is_some() { 48.0 * d } else { 0.0 };
                        r.text(gl, batch, title, m.content.0 + 16.0 * d, cy + 28.0 * d, 17.0 * d, max_w, white, Weight::Regular);
                        r.text(gl, batch, sub, m.content.0 + 16.0 * d, cy + 50.0 * d, 13.0 * d, max_w, quiet, Weight::Regular);
                        if let Some(on) = *tick {
                            draw_tickbox(batch, m.content.0 + m.content.2 - 30.0 * d, cy + rh / 2.0, on, d);
                        }
                        batch.rect(Rect::new(m.content.0 + 16.0 * d, cy + rh - 1.0 * d, m.content.2 - 32.0 * d, 1.0 * d), Rgba::hex(ROW_LINE), 0.0);
                    }
                    cy += rh;
                }
            }
            NavTarget::BrowseHome => {
                self.draw_browse_home(gl, r, batch, thumbs, m, scroll);
            }
            _ => {
                let count = self.browser.visible.len();
                if self.browser.loading {
                    self.content_scroller.set_bounds(0.0);
                    r.text(gl, batch, "Loading…", m.content.0 + 20.0 * d, m.content.1 + 42.0 * d, 15.0 * d, m.content.2 - 40.0 * d, quiet, Weight::Light);
                } else if let Some(err) = &self.browser.error {
                    self.content_scroller.set_bounds(0.0);
                    r.text(gl, batch, err, m.content.0 + 20.0 * d, m.content.1 + 42.0 * d, 14.0 * d, m.content.2 - 40.0 * d, Rgba::hex(0xFF6B6B), Weight::Regular);
                } else if count == 0 {
                    self.content_scroller.set_bounds(0.0);
                    r.text(gl, batch, "Empty folder", m.content.0 + 20.0 * d, m.content.1 + 42.0 * d, 15.0 * d, m.content.2 - 40.0 * d, Rgba::hex(PLACEHOLDER), Weight::Light);
                } else {
                    match self.settings.view {
                        ViewMode::List => {
                            self.content_scroller.set_bounds(m.list_content_height(count) - m.content.3);
                            let first = (scroll / m.row_h).floor().max(0.0) as usize;
                            let last = (((scroll + m.content.3) / m.row_h).ceil() as usize).min(count);
                            for i in first..last {
                                let entry = &self.browser.visible[i];
                                let ry = m.content.1 + i as f32 * m.row_h - scroll;
                                let sel = self.browser.selected.contains(&entry.path);
                                if sel || self.pressed == Some(Hit::EntryRow(i)) {
                                    batch.rect(Rect::new(m.content.0, ry, m.content.2, m.row_h), accent.with_alpha(0.22), 0.0);
                                }
                                let icon_s = 40.0 * d;
                                let ix = m.content.0 + 14.0 * d;
                                let iy = ry + (m.row_h - icon_s) / 2.0;
                                draw_entry_icon(gl, r, batch, thumbs, entry, (ix, iy, icon_s), self.settings.thumbnails, d);

                                let tx = ix + icon_s + 14.0 * d;
                                let max_w = m.content.2 - (tx - m.content.0) - 92.0 * d;
                                r.text(gl, batch, &entry.name, tx, ry + 27.0 * d, 15.0 * d, max_w, white, Weight::Regular);
                                let sub = entry_subtitle(entry);
                                r.text(gl, batch, &sub, tx, ry + 48.0 * d, 12.0 * d, max_w, quiet, Weight::Regular);

                                draw_tickbox(batch, m.content.0 + m.content.2 - 64.0 * d, ry + m.row_h / 2.0, sel, d);
                                // Overflow 3 dots
                                let dx = m.content.0 + m.content.2 - 24.0 * d;
                                for dot in -1..=1 {
                                    batch.circle(dx, ry + m.row_h / 2.0 + dot as f32 * 5.0 * d, 1.7 * d, quiet);
                                }
                                batch.rect(Rect::new(m.content.0 + 14.0 * d, ry + m.row_h - 1.0 * d, m.content.2 - 28.0 * d, 1.0 * d), Rgba::hex(ROW_LINE), 0.0);
                            }
                        }
                        ViewMode::Grid => {
                            self.content_scroller.set_bounds(m.grid_content_height(count) - m.content.3);
                            for i in 0..count {
                                let gr = m.grid_rect(i, scroll);
                                if gr.1 + gr.3 < m.content.1 || gr.1 > m.content.1 + m.content.3 {
                                    continue;
                                }
                                let entry = &self.browser.visible[i];
                                let sel = self.browser.selected.contains(&entry.path);
                                batch.rect(Rect::new(gr.0, gr.1, gr.2, gr.3), if sel { accent.with_alpha(0.22) } else { Rgba::hex(CARD_BG) }, 2.0 * d);
                                batch.outline(Rect::new(gr.0, gr.1, gr.2, gr.3), if sel { accent } else { Rgba::hex(ROW_LINE) }, 2.0 * d, 1.0 * d);
                                let icon_s = 48.0 * d;
                                draw_entry_icon(gl, r, batch, thumbs, entry, (gr.0 + (gr.2 - icon_s) / 2.0, gr.1 + 14.0 * d, icon_s), self.settings.thumbnails, d);
                                let em = 12.0 * d;
                                let tw = r.measure(&entry.name, em, gr.2 - 12.0 * d, Weight::Regular);
                                r.text(gl, batch, &entry.name, gr.0 + (gr.2 - tw) / 2.0, gr.1 + 80.0 * d, em, gr.2 - 12.0 * d, white, Weight::Regular);
                                let sz = if entry.is_dir { "Folder".into() } else { format_bytes(entry.size) };
                                let sw = r.measure(&sz, 10.5 * d, gr.2 - 12.0 * d, Weight::Regular);
                                r.text(gl, batch, &sz, gr.0 + (gr.2 - sw) / 2.0, gr.1 + 98.0 * d, 10.5 * d, gr.2 - 12.0 * d, quiet, Weight::Regular);
                                if sel || self.browser.select_mode {
                                    draw_tickbox(batch, gr.0 + gr.2 - 14.0 * d, gr.1 + 14.0 * d, sel, d);
                                }
                            }
                        }
                    }
                }
            }
        }

        // Holo edge overscroll glow
        let over = self.content_scroller.overscroll();
        if self.settings.glow && over != 0.0 {
            let strength = (over.abs() / (160.0 * d)).min(1.0);
            let y = if over < 0.0 { m.content.1 } else { m.content.1 + m.content.3 };
            batch.glow(Rect::new(m.content.0 + m.content.2 * 0.15, y, m.content.2 * 0.7, 1.0), accent.with_alpha(0.55 * strength), 0.0, 26.0 * d * (0.5 + strength));
        }
        // Pull-to-refresh indicator & background refresh bar
        if over < 0.0 && self.browser.current != NavTarget::Settings {
            let pull = -over;
            let thresh = PULL_REFRESH_DP * d;
            let frac = (pull / thresh).min(1.0);
            let line_w = m.content.2 * frac;
            batch.rect(Rect::new(m.content.0 + (m.content.2 - line_w) / 2.0, m.content.1, line_w, 3.0 * d), accent, 0.0);
            if pull > 20.0 * d {
                let lbl = if pull >= thresh { "Release to refresh" } else { "Pull to refresh" };
                let em = 11.5 * d;
                let tw = r.measure(lbl, em, m.content.2 - 32.0 * d, Weight::Medium);
                let pw = tw + 24.0 * d;
                let ph = 26.0 * d;
                let px = m.content.0 + (m.content.2 - pw) / 2.0;
                let py = m.content.1 + 10.0 * d;
                batch.rect(Rect::new(px, py, pw, ph), Rgba::hex(POPUP_BG), 2.0 * d);
                batch.outline(
                    Rect::new(px, py, pw, ph),
                    if pull >= thresh { accent } else { Rgba::hex(POPUP_BORDER) },
                    2.0 * d,
                    1.0 * d,
                );
                r.text(
                    gl,
                    batch,
                    lbl,
                    px + 12.0 * d,
                    py + ph / 2.0 + r.ascent(em) / 2.0 - 0.5 * d,
                    em,
                    tw + 2.0,
                    if pull >= thresh { accent } else { quiet },
                    Weight::Medium,
                );
            }
        }
        if self.refreshing && !self.browser.loading {
            batch.rect(Rect::new(m.content.0, m.content.1, m.content.2, 2.0 * d), accent, 0.0);
        }
    }

    fn draw_browse_home(&mut self, gl: &glow::Context, r: &mut Renderer, batch: &mut Batch, thumbs: &mut ThumbLoader, m: LayoutMetrics, scroll: f32) {
        let d = m.d;
        let pad = 12.0 * d;
        let accent = Rgba::hex(holo::accent());
        let white = Rgba::hex(WHITE);
        let quiet = Rgba::hex(TEXT_QUIET);
        let mut cy = m.content.1 + 12.0 * d - scroll;

        if !self.has_permission {
            let bh = 62.0 * d;
            batch.rect(Rect::new(m.content.0 + pad, cy, m.content.2 - 2.0 * pad, bh), accent.with_alpha(0.16), 2.0 * d);
            batch.outline(Rect::new(m.content.0 + pad, cy, m.content.2 - 2.0 * pad, bh), accent, 2.0 * d, 1.0 * d);
            r.text(gl, batch, "Allow All Files Access", m.content.0 + pad + 12.0 * d, cy + 25.0 * d, 14.5 * d, m.content.2 - 48.0 * d, white, Weight::Medium);
            r.text(gl, batch, "Tap to grant Android storage access for local browsing", m.content.0 + pad + 12.0 * d, cy + 46.0 * d, 12.0 * d, m.content.2 - 48.0 * d, quiet, Weight::Regular);
            cy += bh + 12.0 * d;
        }

        // Primary Internal Storage Card
        let card_h = 74.0 * d;
        let cw = m.content.2 - 2.0 * pad;
        batch.rect(Rect::new(m.content.0 + pad, cy, cw, card_h), Rgba::hex(CARD_BG), 2.0 * d);
        batch.outline(Rect::new(m.content.0 + pad, cy, cw, card_h), Rgba::hex(ROW_LINE), 2.0 * d, 1.0 * d);
        let vol = self.volumes.first();
        let vname = vol.map_or("Internal Storage", |v| v.name.as_str());
        let vsub = vol.map_or_else(String::new, |v| format!("{} / {}", format_bytes(v.used_bytes), format_bytes(v.total_bytes)));
        let ratio = vol.map_or(0.0, |v| v.used_ratio());
        r.text(gl, batch, vname, m.content.0 + pad + 14.0 * d, cy + 26.0 * d, 15.0 * d, cw - 120.0 * d, white, Weight::Medium);
        let sw = r.measure(&vsub, 12.0 * d, 140.0 * d, Weight::Medium);
        r.text(gl, batch, &vsub, m.content.0 + pad + cw - sw - 14.0 * d, cy + 26.0 * d, 12.0 * d, 140.0 * d, accent, Weight::Medium);
        batch.rect(Rect::new(m.content.0 + pad + 14.0 * d, cy + 40.0 * d, cw - 28.0 * d, 4.0 * d), Rgba::hex(ROW_LINE), 0.0);
        batch.rect(Rect::new(m.content.0 + pad + 14.0 * d, cy + 40.0 * d, (cw - 28.0 * d) * ratio, 4.0 * d), accent, 0.0);
        r.text(gl, batch, "Open sidebar for SD, LAN Shares & Cloud Drives", m.content.0 + pad + 14.0 * d, cy + 62.0 * d, 11.5 * d, cw - 28.0 * d, quiet, Weight::Regular);
        cy += card_h + 10.0 * d;

        // Shared Encrypted Private Vault Card
        let vault_h = 58.0 * d;
        let vault_open = vault_mgr::is_unlocked();
        batch.rect(Rect::new(m.content.0 + pad, cy, cw, vault_h), Rgba::hex(CARD_BG), 2.0 * d);
        batch.outline(Rect::new(m.content.0 + pad, cy, cw, vault_h), if vault_open { accent } else { Rgba::hex(ROW_LINE) }, 2.0 * d, 1.0 * d);
        let b_s = 34.0 * d;
        let bx = m.content.0 + pad + 10.0 * d;
        let by = cy + (vault_h - b_s) / 2.0;
        batch.rect(Rect::new(bx, by, b_s, b_s), accent.with_alpha(0.16), 3.0 * d);
        batch.outline(Rect::new(bx, by, b_s, b_s), accent.with_alpha(0.75), 3.0 * d, 1.0 * d);
        // Geometric padlock icon (shackle + body)
        batch.outline(Rect::new(bx + 11.0 * d, by + 7.0 * d, 12.0 * d, 11.0 * d), accent, 5.0 * d, 2.0 * d);
        batch.rect(Rect::new(bx + 9.0 * d, by + 15.0 * d, 16.0 * d, 12.0 * d), accent, 2.0 * d);
        r.text(gl, batch, "Private Vault", bx + b_s + 12.0 * d, cy + 25.0 * d, 14.5 * d, cw - 140.0 * d, white, Weight::Medium);
        let v_sub = if vault_open {
            format!("Unlocked · {} encrypted item(s)", vault_mgr::entry_count())
        } else {
            "Fingerprint & XChaCha20 encrypted".into()
        };
        r.text(gl, batch, &v_sub, bx + b_s + 12.0 * d, cy + 44.0 * d, 11.5 * d, cw - 140.0 * d, quiet, Weight::Regular);
        let pill_txt = if vault_open { "OPEN" } else { "LOCKED" };
        let pw = r.measure(pill_txt, 10.5 * d, 72.0 * d, Weight::Bold) + 16.0 * d;
        let ph = 24.0 * d;
        let px = m.content.0 + pad + cw - pw - 10.0 * d;
        let py = cy + (vault_h - ph) / 2.0;
        batch.rect(Rect::new(px, py, pw, ph), accent.with_alpha(if vault_open { 0.24 } else { 0.12 }), 2.0 * d);
        batch.outline(Rect::new(px, py, pw, ph), accent.with_alpha(0.75), 2.0 * d, 1.0 * d);
        let tw = r.measure(pill_txt, 10.5 * d, pw, Weight::Bold);
        r.text(gl, batch, pill_txt, px + (pw - tw) / 2.0, py + ph / 2.0 + r.ascent(10.5 * d) / 2.0 - 0.5 * d, 10.5 * d, pw, accent, Weight::Bold);
        cy += vault_h + 18.0 * d;

        // CATEGORIES
        r.text_spaced(gl, batch, "CATEGORIES", m.content.0 + pad, cy + 16.0 * d, 12.0 * d, 0.6 * d, cw, accent, Weight::Bold);
        batch.rect(Rect::new(m.content.0 + pad, cy + 22.0 * d, cw, 1.0 * d), accent, 0.0);
        cy += 28.0 * d;

        let gap = 8.0 * d;
        let col_w = (cw - gap) / 2.0;
        let cell_h = 60.0 * d;
        for (i, &cat) in Category::GRID.iter().enumerate() {
            let col = i % 2;
            let row = i / 2;
            let rx = m.content.0 + pad + col as f32 * (col_w + gap);
            let ry = cy + row as f32 * (cell_h + gap);
            batch.rect(Rect::new(rx, ry, col_w, cell_h), Rgba::hex(CARD_BG), 2.0 * d);
            batch.outline(Rect::new(rx, ry, col_w, cell_h), Rgba::hex(ROW_LINE), 2.0 * d, 1.0 * d);
            let b_s = 34.0 * d;
            batch.rect(Rect::new(rx + 10.0 * d, ry + (cell_h - b_s) / 2.0, b_s, b_s), Rgba::hex(0x181818), 3.0 * d);
            batch.outline(Rect::new(rx + 10.0 * d, ry + (cell_h - b_s) / 2.0, b_s, b_s), Rgba::hex(0x2E2E2E), 3.0 * d, 1.0 * d);
            let tag = cat.tag();
            let tw = r.measure(tag, 10.5 * d, b_s, Weight::Bold);
            r.text(gl, batch, tag, rx + 10.0 * d + (b_s - tw) / 2.0, ry + cell_h / 2.0 + r.ascent(10.5 * d) / 2.0 - 1.0 * d, 10.5 * d, b_s, accent, Weight::Bold);

            let (_, cnt, bytes) = self.stats.counts[i];
            r.text(gl, batch, cat.label(), rx + 52.0 * d, ry + 26.0 * d, 13.5 * d, col_w - 60.0 * d, white, Weight::Regular);
            let meta = if cnt > 0 { format!("{cnt} · {}", format_bytes(bytes)) } else { "0 items".into() };
            r.text(gl, batch, &meta, rx + 52.0 * d, ry + 45.0 * d, 11.0 * d, col_w - 60.0 * d, quiet, Weight::Regular);
        }
        cy += 4.0 * (cell_h + gap) + 12.0 * d;

        // Large files cleaner card
        let lf_h = 56.0 * d;
        batch.rect(Rect::new(m.content.0 + pad, cy, cw, lf_h), Rgba::hex(CARD_BG), 2.0 * d);
        batch.outline(Rect::new(m.content.0 + pad, cy, cw, lf_h), Rgba::hex(ROW_LINE), 2.0 * d, 1.0 * d);
        r.text(gl, batch, "Large files (> 20 MB)", m.content.0 + pad + 14.0 * d, cy + 25.0 * d, 14.0 * d, cw - 80.0 * d, white, Weight::Regular);
        let lf_sub = format!("{} file(s) found — review & free up space", self.stats.total_large);
        r.text(gl, batch, &lf_sub, m.content.0 + pad + 14.0 * d, cy + 44.0 * d, 11.5 * d, cw - 80.0 * d, quiet, Weight::Regular);
        cy += lf_h + 18.0 * d;

        // RECENT
        r.text_spaced(gl, batch, "RECENT", m.content.0 + pad, cy + 16.0 * d, 12.0 * d, 0.6 * d, cw, accent, Weight::Bold);
        batch.rect(Rect::new(m.content.0 + pad, cy + 22.0 * d, cw, 1.0 * d), accent, 0.0);
        cy += 28.0 * d;
        let rh = 60.0 * d;
        for entry in &self.recent {
            if cy + rh >= m.content.1 && cy <= m.content.1 + m.content.3 {
                draw_entry_icon(gl, r, batch, thumbs, entry, (m.content.0 + pad, cy + 10.0 * d, 40.0 * d), self.settings.thumbnails, d);
                let tx = m.content.0 + pad + 52.0 * d;
                r.text(gl, batch, &entry.name, tx, cy + 26.0 * d, 14.5 * d, cw - 60.0 * d, white, Weight::Regular);
                let sub = entry_subtitle(entry);
                r.text(gl, batch, &sub, tx, cy + 45.0 * d, 11.5 * d, cw - 60.0 * d, quiet, Weight::Regular);
                batch.rect(Rect::new(m.content.0 + pad, cy + rh - 1.0 * d, cw, 1.0 * d), Rgba::hex(ROW_LINE), 0.0);
            }
            cy += rh;
        }
        let total_h = (cy + scroll) - m.content.1 + 16.0 * d;
        self.content_scroller.set_bounds(total_h - m.content.3);
    }

    fn draw_dialog(&self, gl: &glow::Context, r: &mut Renderer, batch: &mut Batch, m: LayoutMetrics) {
        let d = m.d;
        let accent = Rgba::hex(holo::accent());
        let white = Rgba::hex(WHITE);
        let quiet = Rgba::hex(TEXT_QUIET);

        batch.rect(Rect::new(0.0, 0.0, m.screen_w, m.screen_h), Rgba::hex(BLACK).with_alpha(0.65), 0.0);
        let dr = self.dialog_rect(m);
        batch.glow(Rect::new(dr.0, dr.1 + 4.0 * d, dr.2, dr.3), Rgba::hex(BLACK).with_alpha(0.85), 2.0 * d, 16.0 * d);
        batch.rect(Rect::new(dr.0, dr.1, dr.2, dr.3), Rgba::hex(POPUP_BG), 2.0 * d);
        batch.outline(Rect::new(dr.0, dr.1, dr.2, dr.3), Rgba::hex(POPUP_BORDER), 2.0 * d, 1.0 * d);

        let Some(dlg) = &self.dialog else { return };
        match dlg {
            Dialog::NewMenu => {
                let items: &[&str] = if matches!(self.browser.current, NavTarget::Vault { .. }) {
                    &["NEW VAULT FOLDER", "CHANGE VAULT PASSWORD"]
                } else {
                    &["NEW FOLDER", "ADD LAN SHARE (SMB / SFTP / DAV / FTP)", "CONNECT CLOUD DRIVE"]
                };
                for (i, lbl) in items.iter().enumerate() {
                    let ry = dr.1 + i as f32 * 52.0 * d;
                    if i + 1 < items.len() {
                        batch.rect(Rect::new(dr.0 + 1.0 * d, ry + 51.0 * d, dr.2 - 2.0 * d, 1.0 * d), Rgba::hex(POPUP_LINE), 0.0);
                    }
                    r.text_spaced(gl, batch, lbl, dr.0 + 16.0 * d, ry + 31.0 * d, 13.0 * d, 0.5 * d, dr.2 - 32.0 * d, white, Weight::Medium);
                }
            }
            Dialog::SortMenu => {
                r.text_spaced(gl, batch, "SORT BY", dr.0 + 16.0 * d, dr.1 + 31.0 * d, 13.0 * d, 0.6 * d, dr.2 - 32.0 * d, accent, Weight::Bold);
                batch.rect(Rect::new(dr.0 + 1.0 * d, dr.1 + 48.0 * d, dr.2 - 2.0 * d, 2.0 * d), accent, 0.0);
                for (i, &opt) in SortBy::ALL.iter().enumerate() {
                    let ry = dr.1 + 50.0 * d + i as f32 * 48.0 * d;
                    let active = self.settings.sort == opt;
                    if active {
                        batch.rect(Rect::new(dr.0 + 1.0 * d, ry, dr.2 - 2.0 * d, 47.0 * d), accent.with_alpha(0.14), 0.0);
                        batch.rect(Rect::new(dr.0 + 1.0 * d, ry, 3.0 * d, 47.0 * d), accent, 0.0);
                    }
                    r.text(gl, batch, opt.label(), dr.0 + 16.0 * d, ry + 29.0 * d, 15.0 * d, dr.2 - 110.0 * d, if active { white } else { Rgba::hex(0xCCCCCC) }, if active { Weight::Medium } else { Weight::Light });
                    if active {
                        let tag = opt.order_label(self.settings.sort_desc);
                        let tw = r.measure(tag, 12.5 * d, 90.0 * d, Weight::Medium);
                        r.text(gl, batch, tag, dr.0 + dr.2 - tw - 16.0 * d, ry + 29.0 * d, 12.5 * d, 90.0 * d, accent, Weight::Medium);
                    }
                    batch.rect(Rect::new(dr.0 + 1.0 * d, ry + 47.0 * d, dr.2 - 2.0 * d, 1.0 * d), Rgba::hex(POPUP_LINE), 0.0);
                }
                let oy = dr.1 + 50.0 * d + SortBy::ALL.len() as f32 * 48.0 * d;
                r.text(gl, batch, "Order", dr.0 + 16.0 * d, oy + 29.0 * d, 14.5 * d, dr.2 - 140.0 * d, quiet, Weight::Regular);
                let order_txt = format!("{}  \u{21C5}", self.settings.sort.order_label(self.settings.sort_desc));
                let ow = r.measure(&order_txt, 13.0 * d, 120.0 * d, Weight::Medium);
                r.text(gl, batch, &order_txt, dr.0 + dr.2 - ow - 16.0 * d, oy + 29.0 * d, 13.0 * d, 120.0 * d, accent, Weight::Medium);
            }
            Dialog::ItemMenu(entry) => {
                r.text(gl, batch, &entry.name, dr.0 + 16.0 * d, dr.1 + 26.0 * d, 14.5 * d, dr.2 - 32.0 * d, white, Weight::Medium);
                let sub = entry_subtitle(entry);
                r.text(gl, batch, &sub, dr.0 + 16.0 * d, dr.1 + 45.0 * d, 11.5 * d, dr.2 - 32.0 * d, quiet, Weight::Regular);
                batch.rect(Rect::new(dr.0 + 1.0 * d, dr.1 + 55.0 * d, dr.2 - 2.0 * d, 1.0 * d), Rgba::hex(POPUP_LINE), 0.0);
                let fav_lbl = if self.browser.favorites.contains(&entry.path) { "Remove from Favorites" } else { "Add to Favorites" };
                let is_local = matches!(self.active_backend(), BackendId::Local(_));
                let is_arc = is_local && files_vfs::local::is_supported_archive(&entry.name);
                let mut rows: Vec<(&str, Rgba)> = if matches!(self.browser.current, NavTarget::Vault { .. }) {
                    vec![
                        ("Open", white),
                        ("Restore out of Vault", accent),
                        ("Rename", white),
                        ("Delete permanently", Rgba::hex(0xFF6B6B)),
                    ]
                } else if self.browser.current == NavTarget::Trash {
                    vec![("Restore", accent), ("Delete permanently", Rgba::hex(0xFF6B6B)), ("Cancel", quiet)]
                } else {
                    let mut v = vec![("Open", white), ("Copy", white), ("Move", white), ("Rename", white), (fav_lbl, white)];
                    if is_local {
                        v.push(("Move to Private Vault", accent));
                        v.push(("Compress to ZIP", white));
                    }
                    if is_arc {
                        let lbl = if entry.name.to_ascii_lowercase().ends_with(".rar") {
                            "Extract RAR here"
                        } else {
                            "Extract ZIP here"
                        };
                        v.push((lbl, accent));
                    }
                    v.push(("Delete", Rgba::hex(0xFF6B6B)));
                    v
                };
                for (i, (lbl, col)) in rows.drain(..).enumerate() {
                    let ry = dr.1 + 56.0 * d + i as f32 * 48.0 * d;
                    r.text(gl, batch, lbl, dr.0 + 16.0 * d, ry + 29.0 * d, 15.0 * d, dr.2 - 32.0 * d, col, Weight::Light);
                    batch.rect(Rect::new(dr.0 + 1.0 * d, ry + 47.0 * d, dr.2 - 2.0 * d, 1.0 * d), Rgba::hex(POPUP_LINE), 0.0);
                }
            }
            Dialog::TextInput { title, value, .. } => {
                r.text_spaced(gl, batch, title, dr.0 + 16.0 * d, dr.1 + 30.0 * d, 13.0 * d, 0.6 * d, dr.2 - 32.0 * d, accent, Weight::Bold);
                let display = if value.is_empty() { "Enter name…" } else { value.as_str() };
                let col = if value.is_empty() { Rgba::hex(PLACEHOLDER) } else { white };
                r.text(gl, batch, display, dr.0 + 16.0 * d, dr.1 + 82.0 * d, 16.0 * d, dr.2 - 32.0 * d, col, Weight::Light);
                batch.rect(Rect::new(dr.0 + 16.0 * d, dr.1 + 92.0 * d, dr.2 - 32.0 * d, 2.0 * d), accent, 0.0);
                batch.rect(Rect::new(dr.0, dr.1 + dr.3 - 50.0 * d, dr.2, 1.0 * d), Rgba::hex(POPUP_LINE), 0.0);
                r.text_spaced(gl, batch, "CANCEL", dr.0 + 42.0 * d, dr.1 + dr.3 - 20.0 * d, 13.0 * d, 0.5 * d, 100.0 * d, quiet, Weight::Medium);
                r.text_spaced(gl, batch, "OK", dr.0 + dr.2 * 0.72, dr.1 + dr.3 - 20.0 * d, 13.0 * d, 0.5 * d, 80.0 * d, accent, Weight::Bold);
            }
            Dialog::AddConnection { is_cloud, protocol, active_field, fields } => {
                let title = if *is_cloud { "CONNECT CLOUD DRIVE" } else { "ADD LAN SHARE" };
                r.text_spaced(gl, batch, title, dr.0 + 14.0 * d, dr.1 + 28.0 * d, 12.5 * d, 0.6 * d, dr.2 - 28.0 * d, accent, Weight::Bold);
                let protos = if *is_cloud { Protocol::CLOUDS } else { Protocol::SHARES };
                let pw = (dr.2 - 24.0 * d) / 4.0;
                let py = dr.1 + 42.0 * d;
                for (i, p) in protos.iter().enumerate() {
                    let px = dr.0 + 12.0 * d + i as f32 * pw;
                    let on = *p == *protocol;
                    if on {
                        batch.rect(Rect::new(px + 2.0 * d, py, pw - 4.0 * d, 32.0 * d), accent.with_alpha(0.2), 1.0 * d);
                    }
                    batch.outline(Rect::new(px + 2.0 * d, py, pw - 4.0 * d, 32.0 * d), if on { accent } else { Rgba::hex(POPUP_LINE) }, 1.0 * d, 1.0 * d);
                    let lbl = p.badge();
                    let lw = r.measure(lbl, 11.0 * d, pw - 6.0 * d, Weight::Bold);
                    r.text(gl, batch, lbl, px + (pw - lw) / 2.0, py + 21.0 * d, 11.0 * d, pw - 6.0 * d, if on { white } else { quiet }, Weight::Bold);
                }

                let labels = match protocol {
                    Protocol::S3 => ["Display name", "Endpoint (e.g. s3.amazonaws.com)", "Port", "Bucket", "Access Key ID", "Secret Access Key"],
                    Protocol::GoogleDrive | Protocol::OneDrive | Protocol::Dropbox => [
                        "Account label", "Host (optional)", "Port", "Root folder (optional)", "Email / user", "OAuth Bearer Token",
                    ],
                    _ => ["Display name", "Host / IP / URL", "Port", "Share / base path", "Username", "Password"],
                };
                for (i, lbl) in labels.iter().enumerate() {
                    let fy = dr.1 + 88.0 * d + i as f32 * 46.0 * d;
                    let active = i == *active_field;
                    r.text(gl, batch, lbl, dr.0 + 14.0 * d, fy + 12.0 * d, 10.5 * d, dr.2 - 28.0 * d, if active { accent } else { quiet }, Weight::Regular);
                    let raw = &fields[i];
                    let shown = if i == 5 && !raw.is_empty() { "•".repeat(raw.chars().count().min(18)) } else { raw.clone() };
                    let text = if shown.is_empty() { "Tap to edit".into() } else { shown };
                    let col = if raw.is_empty() { Rgba::hex(PLACEHOLDER) } else { white };
                    r.text(gl, batch, &text, dr.0 + 14.0 * d, fy + 33.0 * d, 14.0 * d, dr.2 - 28.0 * d, col, Weight::Light);
                    batch.rect(Rect::new(dr.0 + 14.0 * d, fy + 40.0 * d, dr.2 - 28.0 * d, if active { 2.0 * d } else { 1.0 * d }), if active { accent } else { Rgba::hex(POPUP_LINE) }, 0.0);
                }

                batch.rect(Rect::new(dr.0, dr.1 + dr.3 - 50.0 * d, dr.2, 1.0 * d), Rgba::hex(POPUP_LINE), 0.0);
                r.text_spaced(gl, batch, "CANCEL", dr.0 + 42.0 * d, dr.1 + dr.3 - 20.0 * d, 13.0 * d, 0.5 * d, 100.0 * d, quiet, Weight::Medium);
                r.text_spaced(gl, batch, "CONNECT", dr.0 + dr.2 * 0.62, dr.1 + dr.3 - 20.0 * d, 13.0 * d, 0.5 * d, 110.0 * d, accent, Weight::Bold);
            }
            Dialog::ConfirmDeleteConn(_) => {
                r.text(gl, batch, "Remove this saved connection?", dr.0 + 16.0 * d, dr.1 + 48.0 * d, 15.0 * d, dr.2 - 32.0 * d, white, Weight::Regular);
                batch.rect(Rect::new(dr.0, dr.1 + dr.3 - 50.0 * d, dr.2, 1.0 * d), Rgba::hex(POPUP_LINE), 0.0);
                r.text_spaced(gl, batch, "CANCEL", dr.0 + 42.0 * d, dr.1 + dr.3 - 20.0 * d, 13.0 * d, 0.5 * d, 100.0 * d, quiet, Weight::Medium);
                r.text_spaced(gl, batch, "REMOVE", dr.0 + dr.2 * 0.64, dr.1 + dr.3 - 20.0 * d, 13.0 * d, 0.5 * d, 100.0 * d, Rgba::hex(0xFF6B6B), Weight::Bold);
            }
            Dialog::VaultSetup { active_field, pwd, confirm } => {
                r.text_spaced(gl, batch, "CREATE PRIVATE VAULT", dr.0 + 16.0 * d, dr.1 + 30.0 * d, 13.0 * d, 0.6 * d, dr.2 - 32.0 * d, accent, Weight::Bold);
                let fields = [("Vault password (min 4 chars)", pwd.as_str()), ("Confirm password", confirm.as_str())];
                for (i, (lbl, raw)) in fields.iter().enumerate() {
                    let fy = dr.1 + 48.0 * d + i as f32 * 62.0 * d;
                    let active = i == *active_field;
                    r.text(gl, batch, lbl, dr.0 + 16.0 * d, fy + 16.0 * d, 11.5 * d, dr.2 - 32.0 * d, if active { accent } else { quiet }, Weight::Regular);
                    let shown = if raw.is_empty() { "Tap to type…".into() } else { "•".repeat(raw.chars().count().min(24)) };
                    let col = if raw.is_empty() { Rgba::hex(PLACEHOLDER) } else { white };
                    r.text(gl, batch, &shown, dr.0 + 16.0 * d, fy + 40.0 * d, 16.0 * d, dr.2 - 32.0 * d, col, Weight::Light);
                    batch.rect(Rect::new(dr.0 + 16.0 * d, fy + 48.0 * d, dr.2 - 32.0 * d, if active { 2.0 * d } else { 1.0 * d }), if active { accent } else { Rgba::hex(POPUP_LINE) }, 0.0);
                }
                if let Some(err) = &self.dialog_error {
                    r.text(gl, batch, err, dr.0 + 16.0 * d, dr.1 + dr.3 - 58.0 * d, 12.0 * d, dr.2 - 32.0 * d, Rgba::hex(0xFF6B6B), Weight::Medium);
                }
                batch.rect(Rect::new(dr.0, dr.1 + dr.3 - 50.0 * d, dr.2, 1.0 * d), Rgba::hex(POPUP_LINE), 0.0);
                r.text_spaced(gl, batch, "CANCEL", dr.0 + 42.0 * d, dr.1 + dr.3 - 20.0 * d, 13.0 * d, 0.5 * d, 100.0 * d, quiet, Weight::Medium);
                r.text_spaced(gl, batch, "CREATE", dr.0 + dr.2 * 0.65, dr.1 + dr.3 - 20.0 * d, 13.0 * d, 0.5 * d, 100.0 * d, accent, Weight::Bold);
            }
            Dialog::VaultUnlock { pwd, has_bio } => {
                r.text_spaced(gl, batch, "UNLOCK PRIVATE VAULT", dr.0 + 16.0 * d, dr.1 + 30.0 * d, 13.0 * d, 0.6 * d, dr.2 - 32.0 * d, accent, Weight::Bold);
                let shown = if pwd.is_empty() { "Enter vault password…".into() } else { "•".repeat(pwd.chars().count().min(24)) };
                let col = if pwd.is_empty() { Rgba::hex(PLACEHOLDER) } else { white };
                r.text(gl, batch, &shown, dr.0 + 16.0 * d, dr.1 + 82.0 * d, 16.0 * d, dr.2 - 32.0 * d, col, Weight::Light);
                batch.rect(Rect::new(dr.0 + 16.0 * d, dr.1 + 92.0 * d, dr.2 - 32.0 * d, 2.0 * d), accent, 0.0);
                if *has_bio {
                    let by = dr.1 + 116.0 * d;
                    let bh = 38.0 * d;
                    batch.rect(Rect::new(dr.0 + 16.0 * d, by, dr.2 - 32.0 * d, bh), accent.with_alpha(0.16), 2.0 * d);
                    batch.outline(Rect::new(dr.0 + 16.0 * d, by, dr.2 - 32.0 * d, bh), accent, 2.0 * d, 1.0 * d);
                    let lbl = "UNLOCK WITH FINGERPRINT";
                    let tw = r.measure_spaced(lbl, 12.0 * d, 0.5 * d, Weight::Bold);
                    r.text_spaced(gl, batch, lbl, dr.0 + (dr.2 - tw) / 2.0, by + bh / 2.0 + r.ascent(12.0 * d) / 2.0 - 0.5 * d, 12.0 * d, 0.5 * d, dr.2 - 40.0 * d, accent, Weight::Bold);
                }
                if let Some(err) = &self.dialog_error {
                    r.text(gl, batch, err, dr.0 + 16.0 * d, dr.1 + dr.3 - 58.0 * d, 12.0 * d, dr.2 - 32.0 * d, Rgba::hex(0xFF6B6B), Weight::Medium);
                }
                batch.rect(Rect::new(dr.0, dr.1 + dr.3 - 50.0 * d, dr.2, 1.0 * d), Rgba::hex(POPUP_LINE), 0.0);
                r.text_spaced(gl, batch, "CANCEL", dr.0 + 42.0 * d, dr.1 + dr.3 - 20.0 * d, 13.0 * d, 0.5 * d, 100.0 * d, quiet, Weight::Medium);
                r.text_spaced(gl, batch, "UNLOCK", dr.0 + dr.2 * 0.65, dr.1 + dr.3 - 20.0 * d, 13.0 * d, 0.5 * d, 100.0 * d, accent, Weight::Bold);
            }
            Dialog::VaultChangePwd { active_field, old_pwd, new_pwd } => {
                r.text_spaced(gl, batch, "CHANGE VAULT PASSWORD", dr.0 + 16.0 * d, dr.1 + 30.0 * d, 13.0 * d, 0.6 * d, dr.2 - 32.0 * d, accent, Weight::Bold);
                let fields = [("Current password", old_pwd.as_str()), ("New password (min 4 chars)", new_pwd.as_str())];
                for (i, (lbl, raw)) in fields.iter().enumerate() {
                    let fy = dr.1 + 48.0 * d + i as f32 * 62.0 * d;
                    let active = i == *active_field;
                    r.text(gl, batch, lbl, dr.0 + 16.0 * d, fy + 16.0 * d, 11.5 * d, dr.2 - 32.0 * d, if active { accent } else { quiet }, Weight::Regular);
                    let shown = if raw.is_empty() { "Tap to type…".into() } else { "•".repeat(raw.chars().count().min(24)) };
                    let col = if raw.is_empty() { Rgba::hex(PLACEHOLDER) } else { white };
                    r.text(gl, batch, &shown, dr.0 + 16.0 * d, fy + 40.0 * d, 16.0 * d, dr.2 - 32.0 * d, col, Weight::Light);
                    batch.rect(Rect::new(dr.0 + 16.0 * d, fy + 48.0 * d, dr.2 - 32.0 * d, if active { 2.0 * d } else { 1.0 * d }), if active { accent } else { Rgba::hex(POPUP_LINE) }, 0.0);
                }
                if let Some(err) = &self.dialog_error {
                    r.text(gl, batch, err, dr.0 + 16.0 * d, dr.1 + dr.3 - 58.0 * d, 12.0 * d, dr.2 - 32.0 * d, Rgba::hex(0xFF6B6B), Weight::Medium);
                }
                batch.rect(Rect::new(dr.0, dr.1 + dr.3 - 50.0 * d, dr.2, 1.0 * d), Rgba::hex(POPUP_LINE), 0.0);
                r.text_spaced(gl, batch, "CANCEL", dr.0 + 42.0 * d, dr.1 + dr.3 - 20.0 * d, 13.0 * d, 0.5 * d, 100.0 * d, quiet, Weight::Medium);
                r.text_spaced(gl, batch, "SAVE", dr.0 + dr.2 * 0.69, dr.1 + dr.3 - 20.0 * d, 13.0 * d, 0.5 * d, 100.0 * d, accent, Weight::Bold);
            }
        }
    }
}

fn archive_extract_dir(archive_path: &str) -> String {
    let low = archive_path.to_ascii_lowercase();
    if low.ends_with(".zip") || low.ends_with(".rar") {
        archive_path[..archive_path.len() - 4].to_string()
    } else {
        format!("{archive_path}_extracted")
    }
}

fn entry_subtitle(e: &Entry) -> String {
    if !e.mime.is_empty() && e.mime.starts_with("From ") {
        return e.mime.clone();
    }
    let date = format_date(e.modified);
    if e.is_dir {
        if date.is_empty() { "Folder".into() } else { format!("Folder · {date}") }
    } else if date.is_empty() {
        format_bytes(e.size)
    } else {
        format!("{} · {date}", format_bytes(e.size))
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_entry_icon(
    gl: &glow::Context,
    r: &mut Renderer,
    batch: &mut Batch,
    thumbs: &mut ThumbLoader,
    entry: &Entry,
    (x, y, s): (f32, f32, f32),
    use_thumbs: bool,
    d: f32,
) {
    let accent = Rgba::hex(holo::accent());
    if entry.is_dir {
        batch.rect(Rect::new(x, y, s, s), Rgba::hex(0x161616), 3.0 * d);
        batch.outline(Rect::new(x, y, s, s), Rgba::hex(0x2E2E2E), 3.0 * d, 1.0 * d);
        // Geometric Holo folder tab + body
        batch.rect(Rect::new(x + s * 0.18, y + s * 0.24, s * 0.28, s * 0.12), accent, 1.0 * d);
        batch.rect(Rect::new(x + s * 0.18, y + s * 0.32, s * 0.64, s * 0.44), accent, 2.0 * d);
        return;
    }
    if use_thumbs
        && matches!(entry.kind, EntryKind::Image | EntryKind::Video)
        && (entry.path.starts_with('/') || entry.path.starts_with(vault_mgr::VAULT_URI_PREFIX))
        && let Some(uv) = thumbs.uv(r, &entry.path, entry.modified, entry.size, entry.kind == EntryKind::Video)
    {
        batch.image(Rect::new(x, y, s, s), uv, 3.0 * d, 1.0);
        if entry.kind == EntryKind::Video {
            // Subtle dark badge + play triangle in the bottom-right corner so videos stand out.
            let bw = 22.0 * d;
            let bh = 14.0 * d;
            let bx = x + s - bw - 3.0 * d;
            let by = y + s - bh - 3.0 * d;
            batch.rect(Rect::new(bx, by, bw, bh), Rgba::hex(0x000000).with_alpha(0.72), 2.0 * d);
            let em = 8.5 * d;
            let tw = r.measure("VID", em, bw, Weight::Bold);
            r.text(gl, batch, "VID", bx + (bw - tw) / 2.0, by + bh / 2.0 + r.ascent(em) / 2.0 - 0.5 * d, em, bw, accent, Weight::Bold);
        }
        return;
    }
    batch.rect(Rect::new(x, y, s, s), Rgba::hex(0x161616), 3.0 * d);
    batch.outline(Rect::new(x, y, s, s), Rgba::hex(0x2E2E2E), 3.0 * d, 1.0 * d);
    let tag = entry.kind.tag();
    let em = 10.5 * d;
    let tw = r.measure(tag, em, s - 4.0 * d, Weight::Bold);
    let col = match entry.kind {
        EntryKind::Image | EntryKind::Video => accent,
        EntryKind::Apk => Rgba::hex(0x99CC00),
        EntryKind::Archive => Rgba::hex(0xFFBB33),
        _ => Rgba::hex(0xC8C8C8),
    };
    r.text(gl, batch, tag, x + (s - tw) / 2.0, y + s / 2.0 + r.ascent(em) / 2.0 - 1.0 * d, em, s - 4.0 * d, col, Weight::Bold);
}

fn draw_tickbox(batch: &mut Batch, cx: f32, cy: f32, on: bool, d: f32) {
    let (bx, by, s) = (cx - 9.0 * d, cy - 9.0 * d, 18.0 * d);
    batch.rect(Rect::new(bx, by, s, s), Rgba::hex(BOX_FILL), 0.0);
    batch.outline(Rect::new(bx, by, s, s), Rgba::hex(BOX_EDGE), 0.0, 2.0 * d);
    if on {
        let (ox, oy) = (bx - 5.0 * d, by - 7.0 * d);
        let p = |x: f32, y: f32| (ox + x * d, oy + y * d);
        let accent = Rgba::hex(holo::accent());
        let (a, b, c) = (p(9.0, 15.0), p(14.0, 20.0), p(27.0, 5.0));
        holo::stroke(batch, a, b, 3.5 * d, accent);
        holo::stroke(batch, b, c, 3.5 * d, accent);
    }
}
