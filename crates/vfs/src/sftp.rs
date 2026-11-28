//! Pure-Rust SFTP client built on `russh` + `russh-sftp` (zero OpenSSL / libssh2).

use std::io::{Cursor, Read};
use std::sync::Arc;
use std::time::Duration;

use files_core::model::{ConnectionConfig, Entry};
use russh::client;
use russh::keys::ssh_key::PublicKey;
use russh_sftp::client::SftpSession;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{STREAM_BUF, VfsBackend, VfsError, VfsResult};

struct ClientHandler;

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(&mut self, _server_public_key: &PublicKey) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

pub struct SftpBackend {
    cfg: ConnectionConfig,
    rt: tokio::runtime::Runtime,
}

impl SftpBackend {
    pub fn new(cfg: ConnectionConfig) -> SftpBackend {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        SftpBackend { cfg, rt }
    }

    async fn open_sftp(cfg: &ConnectionConfig) -> VfsResult<SftpSession> {
        let config = Arc::new(client::Config {
            inactivity_timeout: Some(Duration::from_secs(30)),
            ..Default::default()
        });
        let port = if cfg.port == 0 { 22 } else { cfg.port };
        let mut session = client::connect(config, (cfg.host.as_str(), port), ClientHandler)
            .await
            .map_err(|e| VfsError::Protocol(format!("SSH connect: {e}")))?;
        let auth_res = session
            .authenticate_password(&cfg.username, &cfg.secret)
            .await
            .map_err(|e| VfsError::Auth(format!("SSH auth: {e}")))?;
        if !auth_res.success() {
            return Err(VfsError::Auth("SSH password rejected".into()));
        }
        let channel = session
            .channel_open_session()
            .await
            .map_err(|e| VfsError::Protocol(format!("SSH channel: {e}")))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| VfsError::Protocol(format!("SFTP subsystem: {e}")))?;
        SftpSession::new(channel.into_stream())
            .await
            .map_err(|e| VfsError::Protocol(format!("SFTP init: {e}")))
    }

    fn remote_path(&self, path: &str) -> String {
        let base = self.cfg.share_or_bucket.trim();
        let rel = path.trim_matches('/');
        if base.is_empty() {
            if rel.is_empty() { ".".to_string() } else { format!("/{rel}") }
        } else if rel.is_empty() {
            base.to_string()
        } else {
            format!("{}/{rel}", base.trim_end_matches('/'))
        }
    }
}

impl VfsBackend for SftpBackend {
    fn list(&mut self, path: &str) -> VfsResult<Vec<Entry>> {
        let rpath = self.remote_path(path);
        let cfg = self.cfg.clone();
        self.rt.block_on(async move {
            let sftp = Self::open_sftp(&cfg).await?;
            let entries = sftp
                .read_dir(&rpath)
                .await
                .map_err(|e| VfsError::Protocol(format!("SFTP readdir: {e}")))?;
            let mut out = Vec::new();
            for item in entries {
                let name = item.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                let meta = item.metadata();
                let is_dir = meta.is_dir();
                let size = meta.size.unwrap_or(0);
                let modified = meta.mtime.map_or(0, |m| m as i64);
                let full = if path.is_empty() || path == "/" {
                    format!("/{name}")
                } else {
                    format!("{}/{name}", path.trim_end_matches('/'))
                };
                out.push(Entry::new(name, full, is_dir, if is_dir { 0 } else { size }, modified));
            }
            let _ = sftp.close().await;
            Ok(out)
        })
    }

    fn mkdir(&mut self, path: &str) -> VfsResult<()> {
        let rpath = self.remote_path(path);
        let cfg = self.cfg.clone();
        self.rt.block_on(async move {
            let sftp = Self::open_sftp(&cfg).await?;
            sftp.create_dir(&rpath).await.map_err(|e| VfsError::Protocol(format!("SFTP mkdir: {e}")))?;
            let _ = sftp.close().await;
            Ok(())
        })
    }

    fn delete(&mut self, path: &str, is_dir: bool) -> VfsResult<()> {
        let rpath = self.remote_path(path);
        let cfg = self.cfg.clone();
        self.rt.block_on(async move {
            let sftp = Self::open_sftp(&cfg).await?;
            if is_dir {
                sftp.remove_dir(&rpath).await.map_err(|e| VfsError::Protocol(format!("SFTP rmdir: {e}")))?;
            } else {
                sftp.remove_file(&rpath).await.map_err(|e| VfsError::Protocol(format!("SFTP rm: {e}")))?;
            }
            let _ = sftp.close().await;
            Ok(())
        })
    }

    fn rename(&mut self, from: &str, to: &str) -> VfsResult<()> {
        let rf = self.remote_path(from);
        let rt_path = self.remote_path(to);
        let cfg = self.cfg.clone();
        self.rt.block_on(async move {
            let sftp = Self::open_sftp(&cfg).await?;
            sftp.rename(&rf, &rt_path).await.map_err(|e| VfsError::Protocol(format!("SFTP rename: {e}")))?;
            let _ = sftp.close().await;
            Ok(())
        })
    }

    fn read_stream(&mut self, path: &str) -> VfsResult<(Box<dyn Read + Send>, u64)> {
        let rpath = self.remote_path(path);
        let cfg = self.cfg.clone();
        let bytes = self.rt.block_on(async move {
            let sftp = Self::open_sftp(&cfg).await?;
            let mut file = sftp.open(&rpath).await.map_err(|e| VfsError::Protocol(format!("SFTP open: {e}")))?;
            let mut out = Vec::new();
            file.read_to_end(&mut out).await?;
            let _ = sftp.close().await;
            Ok::<Vec<u8>, VfsError>(out)
        })?;
        let len = bytes.len() as u64;
        Ok((Box::new(Cursor::new(bytes)), len))
    }

    fn write_stream(&mut self, path: &str, reader: &mut dyn Read, _size_hint: Option<u64>) -> VfsResult<u64> {
        let rpath = self.remote_path(path);
        let cfg = self.cfg.clone();
        let mut data = Vec::new();
        reader.read_to_end(&mut data)?;
        let len = data.len() as u64;
        self.rt.block_on(async move {
            let sftp = Self::open_sftp(&cfg).await?;
            let mut file = sftp.create(&rpath).await.map_err(|e| VfsError::Protocol(format!("SFTP create: {e}")))?;
            for chunk in data.chunks(STREAM_BUF) {
                file.write_all(chunk).await?;
            }
            file.flush().await?;
            let _ = sftp.close().await;
            Ok(len)
        })
    }
}
