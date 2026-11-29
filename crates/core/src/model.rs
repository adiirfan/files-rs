//! Core domain types for local storage, categories, LAN shares, and cloud drives.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Category {
    Downloads,
    Images,
    Videos,
    Audio,
    Documents,
    Apps,
    Archives,
    Favorites,
    Recent,
    LargeFiles,
}

impl Category {
    pub const GRID: [Category; 8] = [
        Category::Downloads,
        Category::Images,
        Category::Videos,
        Category::Audio,
        Category::Documents,
        Category::Apps,
        Category::Archives,
        Category::Favorites,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Category::Downloads => "Downloads",
            Category::Images => "Images",
            Category::Videos => "Videos",
            Category::Audio => "Audio",
            Category::Documents => "Documents",
            Category::Apps => "Apps (APKs)",
            Category::Archives => "Archives",
            Category::Favorites => "Favorites",
            Category::Recent => "Recent",
            Category::LargeFiles => "Large files",
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            Category::Downloads => "DL",
            Category::Images => "IMG",
            Category::Videos => "VID",
            Category::Audio => "AUD",
            Category::Documents => "DOC",
            Category::Apps => "APK",
            Category::Archives => "ZIP",
            Category::Favorites => "FAV",
            Category::Recent => "REC",
            Category::LargeFiles => "BIG",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EntryKind {
    Dir,
    Image,
    Video,
    Audio,
    Document,
    Archive,
    Apk,
    Other,
}

impl EntryKind {
    pub fn from_name(name: &str, is_dir: bool) -> EntryKind {
        if is_dir {
            return EntryKind::Dir;
        }
        let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
        match ext.as_deref() {
            Some("jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "heic" | "heif" | "avif" | "svg" | "dng" | "raw") => EntryKind::Image,
            Some("mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "3gp" | "ts" | "flv") => EntryKind::Video,
            Some("mp3" | "flac" | "opus" | "ogg" | "wav" | "m4a" | "aac" | "wma" | "alac") => EntryKind::Audio,
            Some("pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "csv" | "json" | "xml" | "html" | "epub" | "rtf" | "log" | "rs" | "java" | "kt" | "py" | "toml" | "yaml" | "yml") => EntryKind::Document,
            Some("zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "7z" | "rar") => EntryKind::Archive,
            Some("apk" | "apks" | "xapk" | "aab") => EntryKind::Apk,
            _ => EntryKind::Other,
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            EntryKind::Dir => "DIR",
            EntryKind::Image => "IMG",
            EntryKind::Video => "VID",
            EntryKind::Audio => "AUD",
            EntryKind::Document => "DOC",
            EntryKind::Archive => "ZIP",
            EntryKind::Apk => "APK",
            EntryKind::Other => "FILE",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Display name (file or folder name).
    pub name: String,
    /// Backend-specific full path or cloud item ID.
    pub path: String,
    pub is_dir: bool,
    pub kind: EntryKind,
    pub size: u64,
    /// Unix timestamp in seconds (0 if unknown).
    pub modified: i64,
    pub hidden: bool,
    /// Optional MIME type or extra subtitle tag.
    pub mime: String,
}

impl Entry {
    pub fn new(name: String, path: String, is_dir: bool, size: u64, modified: i64) -> Entry {
        let hidden = name.starts_with('.');
        let kind = EntryKind::from_name(&name, is_dir);
        Entry { name, path, is_dir, kind, size, modified, hidden, mime: String::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub used_bytes: u64,
    pub total_bytes: u64,
    pub removable: bool,
}

impl VolumeInfo {
    pub fn used_ratio(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            (self.used_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Protocol {
    Smb,
    Sftp,
    WebDav,
    Ftp,
    GoogleDrive,
    OneDrive,
    Dropbox,
    S3,
}

impl Protocol {
    pub const SHARES: [Protocol; 4] = [Protocol::Smb, Protocol::Sftp, Protocol::WebDav, Protocol::Ftp];
    pub const CLOUDS: [Protocol; 4] = [Protocol::GoogleDrive, Protocol::OneDrive, Protocol::Dropbox, Protocol::S3];

    pub fn is_cloud(self) -> bool {
        matches!(self, Protocol::GoogleDrive | Protocol::OneDrive | Protocol::Dropbox | Protocol::S3)
    }

    pub fn badge(self) -> &'static str {
        match self {
            Protocol::Smb => "SMB",
            Protocol::Sftp => "SFTP",
            Protocol::WebDav => "DAV",
            Protocol::Ftp => "FTP",
            Protocol::GoogleDrive => "GDRV",
            Protocol::OneDrive => "ONED",
            Protocol::Dropbox => "DBOX",
            Protocol::S3 => "S3",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Protocol::Smb => "SMB2/3 Share",
            Protocol::Sftp => "SFTP (SSH)",
            Protocol::WebDav => "WebDAV / Nextcloud",
            Protocol::Ftp => "FTP / FTPS",
            Protocol::GoogleDrive => "Google Drive",
            Protocol::OneDrive => "OneDrive",
            Protocol::Dropbox => "Dropbox",
            Protocol::S3 => "S3 / R2 / B2",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Protocol::Smb => 445,
            Protocol::Sftp => 22,
            Protocol::WebDav => 443,
            Protocol::Ftp => 21,
            Protocol::GoogleDrive | Protocol::OneDrive | Protocol::Dropbox | Protocol::S3 => 443,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub id: String,
    pub name: String,
    pub protocol: Protocol,
    /// Hostname/IP (SMB/SFTP/FTP), base URL (WebDAV/S3 endpoint), or cloud account label.
    pub host: String,
    pub port: u16,
    /// SMB share name, S3 bucket, or initial remote path.
    pub share_or_bucket: String,
    pub username: String,
    /// Password, S3 secret key, or OAuth2 bearer access token.
    pub secret: String,
    /// Optional OAuth2 refresh token or S3 region.
    pub extra: String,
    /// Use TLS (FTPS / HTTPS WebDAV).
    pub tls: bool,
}

impl ConnectionConfig {
    pub fn subtitle(&self) -> String {
        match self.protocol {
            Protocol::Smb => {
                if self.share_or_bucket.is_empty() {
                    format!("SMB · {}", self.host)
                } else {
                    format!("SMB · {}/{}", self.host, self.share_or_bucket)
                }
            }
            Protocol::Sftp => format!("SFTP · {}:{}", self.host, self.port),
            Protocol::WebDav => format!("WebDAV · {}", self.host),
            Protocol::Ftp => format!("{} · {}:{}", if self.tls { "FTPS" } else { "FTP" }, self.host, self.port),
            Protocol::GoogleDrive => format!("Google Drive · {}", if self.username.is_empty() { "Connected" } else { &self.username }),
            Protocol::OneDrive => format!("OneDrive · {}", if self.username.is_empty() { "Connected" } else { &self.username }),
            Protocol::Dropbox => format!("Dropbox · {}", if self.username.is_empty() { "Connected" } else { &self.username }),
            Protocol::S3 => format!("S3 · {}/{}", self.host, self.share_or_bucket),
        }
    }
}

/// Identifies a specific storage backend.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BackendId {
    Local(String),
    Remote(String),
}

/// What the main pane is currently displaying.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum NavTarget {
    /// Google Files-style home: Storage summary + Categories grid + Recent.
    BrowseHome,
    /// Category view across local storage (Downloads, Images, Videos, etc.).
    Category(Category),
    /// Local Trash folder (~/.files-rs-trash).
    Trash,
    /// Shared Zero-Knowledge Encrypted Private Vault (/.HoloVault).
    Vault { path: String },
    /// A real directory on a local volume or remote share/cloud.
    Directory { backend: BackendId, path: String },
    /// Virtual listing inside a local .zip archive.
    Archive { zip_path: String },
    /// Holo Settings screen.
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortBy {
    Name,
    Date,
    Size,
    Type,
}

impl SortBy {
    pub const ALL: [SortBy; 4] = [SortBy::Name, SortBy::Date, SortBy::Size, SortBy::Type];

    pub fn next(self) -> SortBy {
        match self {
            SortBy::Name => SortBy::Date,
            SortBy::Date => SortBy::Size,
            SortBy::Size => SortBy::Type,
            SortBy::Type => SortBy::Name,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortBy::Name => "Name",
            SortBy::Date => "Date modified",
            SortBy::Size => "Size",
            SortBy::Type => "Type",
        }
    }

    pub fn order_label(self, reversed: bool) -> &'static str {
        match (self, reversed) {
            (SortBy::Name | SortBy::Type, false) => "A–Z",
            (SortBy::Name | SortBy::Type, true) => "Z–A",
            (SortBy::Date, false) => "Newest",
            (SortBy::Date, true) => "Oldest",
            (SortBy::Size, false) => "Largest",
            (SortBy::Size, true) => "Smallest",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewMode {
    List,
    Grid,
}

impl ViewMode {
    pub fn toggle(self) -> ViewMode {
        match self {
            ViewMode::List => ViewMode::Grid,
            ViewMode::Grid => ViewMode::List,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipMode {
    Copy,
    Move,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clipboard {
    pub mode: ClipMode,
    pub source: BackendId,
    pub items: Vec<Entry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferProgress {
    pub label: String,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub done_items: usize,
    pub total_items: usize,
}

impl TransferProgress {
    pub fn fraction(&self) -> f32 {
        if self.total_bytes > 0 {
            (self.done_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        } else if self.total_items > 0 {
            (self.done_items as f32 / self.total_items as f32).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CategoryStats {
    pub counts: [(Category, usize, u64); 8],
    pub total_large: usize,
}

impl Default for CategoryStats {
    fn default() -> CategoryStats {
        CategoryStats {
            counts: Category::GRID.map(|c| (c, 0, 0)),
            total_large: 0,
        }
    }
}

/// Human-readable byte size (e.g. "1.05 MB", "64.2 GB").
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut u = 0;
    while val >= 1024.0 && u + 1 < UNITS.len() {
        val /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else if val >= 100.0 {
        format!("{val:.0} {}", UNITS[u])
    } else if val >= 10.0 {
        format!("{val:.1} {}", UNITS[u])
    } else {
        format!("{val:.2} {}", UNITS[u])
    }
}

/// Compact human-readable date from unix seconds (UTC approximation, zero deps).
pub fn format_date(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    // Howard Hinnant civil_from_days algorithm.
    let days = ts.div_euclid(86_400) + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{} {:02}, {}", MONTHS[(m - 1).clamp(0, 11) as usize], d, year)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_common_extensions() {
        assert_eq!(EntryKind::from_name("photo.JPG", false), EntryKind::Image);
        assert_eq!(EntryKind::from_name("clip.mkv", false), EntryKind::Video);
        assert_eq!(EntryKind::from_name("track.flac", false), EntryKind::Audio);
        assert_eq!(EntryKind::from_name("app.apk", false), EntryKind::Apk);
        assert_eq!(EntryKind::from_name("backup.tar.zst", false), EntryKind::Archive);
        assert_eq!(EntryKind::from_name("notes.md", false), EntryKind::Document);
        assert_eq!(EntryKind::from_name("folder", true), EntryKind::Dir);
    }

    #[test]
    fn formats_bytes_and_dates() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024 * 1024), "1.00 MB");
        assert_eq!(format_bytes(64 * 1024 * 1024 * 1024), "64.0 GB");
        assert_eq!(format_date(1_700_000_000), "Nov 14, 2023");
    }
}
