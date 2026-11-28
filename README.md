# files-rs

A fast, minimal Holo (Android 4) Android file manager written in Rust, using the same single-draw-call instanced OpenGL ES 3.0 GPU renderer as [`launcher-rs`](https://github.com/adiirfan/launcher-rs).

## Features

- **Holo GPU UI**: Pure black canvas, sharp dividers, Holo accent palette (Blue, Purple, Green, Orange), smooth fling scrolling with Holo overscroll glow, synchronous `RedrawNeeded` Frame 0, and responsive **Sidebar** (slide-out on phones, permanently pinned on landscape/tablets/foldables).
- **Local Storage (Google Files parity)**:
  - Internal Storage, SD Card & USB OTG volume discovery with live usage bars
  - Fast category browsing: Downloads, Images, Videos, Audio, Documents, Apps (APKs), Archives, Favorites, Large files (> 20 MB), Recent
  - Local Trash with restore & empty
  - Pure-Rust ZIP archive browsing & extraction
  - Off-thread image thumbnail decoding directly into the GPU texture atlas
  - Open & Share via zero-dependency `LocalFileProvider`
- **LAN Storage Shares (100% Pure Rust)**:
  - **SMB2/3** (`crates/vfs/src/smb.rs` — TCP + NTLMv2 authentication, zero `libsmbclient`)
  - **SFTP** (`crates/vfs/src/sftp.rs` — `russh` + `russh-sftp`, zero `libssh2`/OpenSSL)
  - **WebDAV** (`crates/vfs/src/webdav.rs` — Nextcloud, OwnCloud, Synology, local WebDAV over `ureq` + `rustls`)
  - **FTP / FTPS** (`crates/vfs/src/ftp.rs` — EPSV/PASV, MLSD/LIST, explicit TLS via `rustls`)
- **Cloud Drives (100% Pure Rust over `rustls`)**:
  - **Google Drive** (REST API v3)
  - **Microsoft OneDrive** (Graph API)
  - **Dropbox** (API v2)
  - **S3-Compatible** (AWS S3, Cloudflare R2, Backblaze B2, MinIO — pure-Rust AWS SigV4)
- **Cross-Storage Streaming Copy / Move**: Stage files on the clipboard and paste across any combination of Local, LAN Share, and Cloud Drive with a live Holo progress bar and cancellation.

## Architecture

- `crates/core` — pure-Rust browser state, models, responsive sidebar geometry, scroller, settings (host-testable)
- `crates/draw` — GPU batching, glyph/icon atlas packing, text layout
- `crates/platform` — shared OpenGL ES 3.0 single-draw-call renderer, Choreographer VSync, refresh-rate voting, JNI utilities
- `crates/vfs` — pure-Rust `VfsBackend` implementations & streaming transfer engine
- `crates/app` — Android `NativeActivity` entry point (`libfiles.so`), Holo UI, background worker & thumbnail decoder
- `android/` — minimal Gradle wrapper (`MainActivity`, `LocalFileProvider`, `Updater`)
