//! Pure-Rust Cloud Drive backends over pooled `ureq` + `rustls`:
//! - Google Drive REST API v3
//! - Microsoft OneDrive (Graph API)
//! - Dropbox API v2
//! - S3-Compatible (AWS S3, Cloudflare R2, Backblaze B2, MinIO) with pure-Rust SigV4.

use std::io::Read;

use chrono::Utc;
use files_core::model::{ConnectionConfig, Entry};
use hmac::{Hmac, Mac};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use quick_xml::Reader;
use quick_xml::events::Event;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{VfsBackend, VfsError, VfsResult, http_agent};

// ============================================================================
// 1. Google Drive REST API v3
// ============================================================================

pub struct GoogleDriveBackend {
    cfg: ConnectionConfig,
    agent: ureq::Agent,
}

impl GoogleDriveBackend {
    pub fn new(cfg: ConnectionConfig) -> GoogleDriveBackend {
        GoogleDriveBackend { cfg, agent: http_agent() }
    }

    fn auth(&self) -> VfsResult<String> {
        if self.cfg.secret.is_empty() {
            return Err(VfsError::Auth("Missing Google Drive OAuth bearer token".into()));
        }
        Ok(format!("Bearer {}", self.cfg.secret))
    }

    fn folder_id(path: &str) -> &str {
        let p = path.trim_matches('/');
        if p.is_empty() { "root" } else { p.rsplit_once('/').map_or(p, |(_, id)| id) }
    }
}

impl VfsBackend for GoogleDriveBackend {
    fn list(&mut self, path: &str) -> VfsResult<Vec<Entry>> {
        let auth = self.auth()?;
        let parent = Self::folder_id(path);
        let q = format!("'{parent}' in parents and trashed = false");
        let url = format!(
            "https://www.googleapis.com/drive/v3/files?q={}&fields=files(id,name,mimeType,size,modifiedTime)&pageSize=200",
            utf8_percent_encode(&q, NON_ALPHANUMERIC)
        );
        let mut resp = self.agent.get(&url).header("Authorization", &auth).call().map_err(|e| VfsError::Protocol(e.to_string()))?;
        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            return Err(VfsError::Auth(format!("Google Drive HTTP {status}")));
        }
        if status >= 400 {
            return Err(VfsError::Protocol(format!("Google Drive HTTP {status}")));
        }
        let json: Value = resp.body_mut().read_json().map_err(|e| VfsError::Protocol(e.to_string()))?;
        let mut out = Vec::new();
        if let Some(files) = json.get("files").and_then(Value::as_array) {
            for f in files {
                let id = f.get("id").and_then(Value::as_str).unwrap_or("");
                let name = f.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let mime = f.get("mimeType").and_then(Value::as_str).unwrap_or("");
                let is_dir = mime == "application/vnd.google-apps.folder";
                let size = f.get("size").and_then(Value::as_str).and_then(|s| s.parse().ok()).unwrap_or(0);
                let modified = f
                    .get("modifiedTime")
                    .and_then(Value::as_str)
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map_or(0, |dt| dt.timestamp());
                let mut e = Entry::new(name, id.to_string(), is_dir, size, modified);
                e.mime = mime.to_string();
                out.push(e);
            }
        }
        Ok(out)
    }

    fn mkdir(&mut self, path: &str) -> VfsResult<()> {
        let auth = self.auth()?;
        let (parent, name) = path.trim_matches('/').rsplit_once('/').unwrap_or(("root", path.trim_matches('/')));
        let body = serde_json::json!({
            "name": name,
            "mimeType": "application/vnd.google-apps.folder",
            "parents": [if parent.is_empty() { "root" } else { parent }]
        });
        let resp = self
            .agent
            .post("https://www.googleapis.com/drive/v3/files")
            .header("Authorization", &auth)
            .send_json(&body)
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("Drive mkdir HTTP {}", resp.status().as_u16())));
        }
        Ok(())
    }

    fn delete(&mut self, path: &str, _is_dir: bool) -> VfsResult<()> {
        let auth = self.auth()?;
        let id = Self::folder_id(path);
        let url = format!("https://www.googleapis.com/drive/v3/files/{id}");
        let resp = self.agent.delete(&url).header("Authorization", &auth).call().map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("Drive delete HTTP {}", resp.status().as_u16())));
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> VfsResult<()> {
        let auth = self.auth()?;
        let id = Self::folder_id(from);
        let new_name = to.rsplit_once('/').map_or(to, |(_, n)| n);
        let url = format!("https://www.googleapis.com/drive/v3/files/{id}");
        let resp = self
            .agent
            .patch(&url)
            .header("Authorization", &auth)
            .send_json(&serde_json::json!({ "name": new_name }))
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("Drive rename HTTP {}", resp.status().as_u16())));
        }
        Ok(())
    }

    fn read_stream(&mut self, path: &str) -> VfsResult<(Box<dyn Read + Send>, u64)> {
        let auth = self.auth()?;
        let id = Self::folder_id(path);
        let url = format!("https://www.googleapis.com/drive/v3/files/{id}?alt=media");
        let resp = self.agent.get(&url).header("Authorization", &auth).call().map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("Drive download HTTP {}", resp.status().as_u16())));
        }
        let len = resp.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|s| s.parse().ok()).unwrap_or(0);
        Ok((Box::new(resp.into_body().into_reader()), len))
    }

    fn write_stream(&mut self, path: &str, reader: &mut dyn Read, _size_hint: Option<u64>) -> VfsResult<u64> {
        let auth = self.auth()?;
        let (parent, name) = path.trim_matches('/').rsplit_once('/').unwrap_or(("root", path.trim_matches('/')));
        let mut data = Vec::new();
        let n = reader.read_to_end(&mut data)?;
        let boundary = "files_rs_boundary_928371";
        let meta = serde_json::json!({ "name": name, "parents": [if parent.is_empty() { "root" } else { parent }] }).to_string();
        let mut body = Vec::with_capacity(meta.len() + data.len() + 256);
        body.extend_from_slice(format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta}\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes());
        body.extend_from_slice(&data);
        body.extend_from_slice(format!("\r\n--{boundary}--").as_bytes());
        let resp = self
            .agent
            .post("https://www.googleapis.com/upload/drive/v3/files?uploadType=multipart")
            .header("Authorization", &auth)
            .header("Content-Type", &format!("multipart/related; boundary={boundary}"))
            .send(&body[..])
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("Drive upload HTTP {}", resp.status().as_u16())));
        }
        Ok(n as u64)
    }
}

// ============================================================================
// 2. Microsoft OneDrive (Graph API)
// ============================================================================

pub struct OneDriveBackend {
    cfg: ConnectionConfig,
    agent: ureq::Agent,
}

impl OneDriveBackend {
    pub fn new(cfg: ConnectionConfig) -> OneDriveBackend {
        OneDriveBackend { cfg, agent: http_agent() }
    }

    fn auth(&self) -> VfsResult<String> {
        if self.cfg.secret.is_empty() {
            return Err(VfsError::Auth("Missing OneDrive OAuth bearer token".into()));
        }
        Ok(format!("Bearer {}", self.cfg.secret))
    }

    fn item_url(path: &str, suffix: &str) -> String {
        let p = path.trim_matches('/');
        if p.is_empty() {
            format!("https://graph.microsoft.com/v1.0/me/drive/root/{suffix}")
        } else {
            format!("https://graph.microsoft.com/v1.0/me/drive/root:/{p}:/{suffix}")
        }
    }
}

impl VfsBackend for OneDriveBackend {
    fn list(&mut self, path: &str) -> VfsResult<Vec<Entry>> {
        let auth = self.auth()?;
        let mut resp = self
            .agent
            .get(&Self::item_url(path, "children?$top=200"))
            .header("Authorization", &auth)
            .call()
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() == 401 {
            return Err(VfsError::Auth("OneDrive token expired".into()));
        }
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("OneDrive HTTP {}", resp.status().as_u16())));
        }
        let json: Value = resp.body_mut().read_json().map_err(|e| VfsError::Protocol(e.to_string()))?;
        let mut out = Vec::new();
        if let Some(arr) = json.get("value").and_then(Value::as_array) {
            for item in arr {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let is_dir = item.get("folder").is_some();
                let size = item.get("size").and_then(Value::as_u64).unwrap_or(0);
                let modified = item
                    .get("lastModifiedDateTime")
                    .and_then(Value::as_str)
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map_or(0, |dt| dt.timestamp());
                let full = if path.is_empty() || path == "/" {
                    format!("/{name}")
                } else {
                    format!("{}/{name}", path.trim_end_matches('/'))
                };
                out.push(Entry::new(name, full, is_dir, size, modified));
            }
        }
        Ok(out)
    }

    fn mkdir(&mut self, path: &str) -> VfsResult<()> {
        let auth = self.auth()?;
        let (parent, name) = path.trim_matches('/').rsplit_once('/').unwrap_or(("", path.trim_matches('/')));
        let resp = self
            .agent
            .post(&Self::item_url(parent, "children"))
            .header("Authorization", &auth)
            .send_json(&serde_json::json!({ "name": name, "folder": {}, "@microsoft.graph.conflictBehavior": "rename" }))
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("OneDrive mkdir HTTP {}", resp.status().as_u16())));
        }
        Ok(())
    }

    fn delete(&mut self, path: &str, _is_dir: bool) -> VfsResult<()> {
        let auth = self.auth()?;
        let p = path.trim_matches('/');
        let url = format!("https://graph.microsoft.com/v1.0/me/drive/root:/{p}");
        let resp = self.agent.delete(&url).header("Authorization", &auth).call().map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("OneDrive delete HTTP {}", resp.status().as_u16())));
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> VfsResult<()> {
        let auth = self.auth()?;
        let p = from.trim_matches('/');
        let new_name = to.rsplit_once('/').map_or(to, |(_, n)| n);
        let url = format!("https://graph.microsoft.com/v1.0/me/drive/root:/{p}");
        let resp = self
            .agent
            .patch(&url)
            .header("Authorization", &auth)
            .send_json(&serde_json::json!({ "name": new_name }))
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("OneDrive rename HTTP {}", resp.status().as_u16())));
        }
        Ok(())
    }

    fn read_stream(&mut self, path: &str) -> VfsResult<(Box<dyn Read + Send>, u64)> {
        let auth = self.auth()?;
        let resp = self.agent.get(&Self::item_url(path, "content")).header("Authorization", &auth).call().map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("OneDrive download HTTP {}", resp.status().as_u16())));
        }
        let len = resp.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|s| s.parse().ok()).unwrap_or(0);
        Ok((Box::new(resp.into_body().into_reader()), len))
    }

    fn write_stream(&mut self, path: &str, reader: &mut dyn Read, _size_hint: Option<u64>) -> VfsResult<u64> {
        let auth = self.auth()?;
        let mut data = Vec::new();
        let n = reader.read_to_end(&mut data)?;
        let resp = self
            .agent
            .put(&Self::item_url(path, "content"))
            .header("Authorization", &auth)
            .header("Content-Type", "application/octet-stream")
            .send(&data[..])
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("OneDrive upload HTTP {}", resp.status().as_u16())));
        }
        Ok(n as u64)
    }
}

// ============================================================================
// 3. Dropbox API v2
// ============================================================================

pub struct DropboxBackend {
    cfg: ConnectionConfig,
    agent: ureq::Agent,
}

impl DropboxBackend {
    pub fn new(cfg: ConnectionConfig) -> DropboxBackend {
        DropboxBackend { cfg, agent: http_agent() }
    }

    fn auth(&self) -> VfsResult<String> {
        if self.cfg.secret.is_empty() {
            return Err(VfsError::Auth("Missing Dropbox access token".into()));
        }
        Ok(format!("Bearer {}", self.cfg.secret))
    }

    fn norm(path: &str) -> String {
        let p = path.trim_matches('/');
        if p.is_empty() { String::new() } else { format!("/{p}") }
    }
}

impl VfsBackend for DropboxBackend {
    fn list(&mut self, path: &str) -> VfsResult<Vec<Entry>> {
        let auth = self.auth()?;
        let mut resp = self
            .agent
            .post("https://api.dropboxapi.com/2/files/list_folder")
            .header("Authorization", &auth)
            .send_json(&serde_json::json!({ "path": Self::norm(path), "limit": 200 }))
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() == 401 {
            return Err(VfsError::Auth("Dropbox token invalid".into()));
        }
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("Dropbox HTTP {}", resp.status().as_u16())));
        }
        let json: Value = resp.body_mut().read_json().map_err(|e| VfsError::Protocol(e.to_string()))?;
        let mut out = Vec::new();
        if let Some(arr) = json.get("entries").and_then(Value::as_array) {
            for e in arr {
                let tag = e.get(".tag").and_then(Value::as_str).unwrap_or("file");
                let name = e.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let full = e.get("path_display").and_then(Value::as_str).unwrap_or("").to_string();
                let is_dir = tag == "folder";
                let size = e.get("size").and_then(Value::as_u64).unwrap_or(0);
                let modified = e
                    .get("server_modified")
                    .and_then(Value::as_str)
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map_or(0, |dt| dt.timestamp());
                out.push(Entry::new(name, full, is_dir, size, modified));
            }
        }
        Ok(out)
    }

    fn mkdir(&mut self, path: &str) -> VfsResult<()> {
        let auth = self.auth()?;
        let resp = self
            .agent
            .post("https://api.dropboxapi.com/2/files/create_folder_v2")
            .header("Authorization", &auth)
            .send_json(&serde_json::json!({ "path": Self::norm(path), "autorename": false }))
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("Dropbox mkdir HTTP {}", resp.status().as_u16())));
        }
        Ok(())
    }

    fn delete(&mut self, path: &str, _is_dir: bool) -> VfsResult<()> {
        let auth = self.auth()?;
        let resp = self
            .agent
            .post("https://api.dropboxapi.com/2/files/delete_v2")
            .header("Authorization", &auth)
            .send_json(&serde_json::json!({ "path": Self::norm(path) }))
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("Dropbox delete HTTP {}", resp.status().as_u16())));
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> VfsResult<()> {
        let auth = self.auth()?;
        let resp = self
            .agent
            .post("https://api.dropboxapi.com/2/files/move_v2")
            .header("Authorization", &auth)
            .send_json(&serde_json::json!({ "from_path": Self::norm(from), "to_path": Self::norm(to) }))
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("Dropbox move HTTP {}", resp.status().as_u16())));
        }
        Ok(())
    }

    fn read_stream(&mut self, path: &str) -> VfsResult<(Box<dyn Read + Send>, u64)> {
        let auth = self.auth()?;
        let arg = serde_json::json!({ "path": Self::norm(path) }).to_string();
        let resp = self
            .agent
            .post("https://content.dropboxapi.com/2/files/download")
            .header("Authorization", &auth)
            .header("Dropbox-API-Arg", &arg)
            .send_empty()
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("Dropbox download HTTP {}", resp.status().as_u16())));
        }
        let len = resp.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|s| s.parse().ok()).unwrap_or(0);
        Ok((Box::new(resp.into_body().into_reader()), len))
    }

    fn write_stream(&mut self, path: &str, reader: &mut dyn Read, _size_hint: Option<u64>) -> VfsResult<u64> {
        let auth = self.auth()?;
        let mut data = Vec::new();
        let n = reader.read_to_end(&mut data)?;
        let arg = serde_json::json!({ "path": Self::norm(path), "mode": "overwrite" }).to_string();
        let resp = self
            .agent
            .post("https://content.dropboxapi.com/2/files/upload")
            .header("Authorization", &auth)
            .header("Dropbox-API-Arg", &arg)
            .header("Content-Type", "application/octet-stream")
            .send(&data[..])
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("Dropbox upload HTTP {}", resp.status().as_u16())));
        }
        Ok(n as u64)
    }
}

// ============================================================================
// 4. S3-Compatible (AWS S3, Cloudflare R2, Backblaze B2, MinIO) — Pure-Rust SigV4
// ============================================================================

pub struct S3Backend {
    cfg: ConnectionConfig,
    agent: ureq::Agent,
}

impl S3Backend {
    pub fn new(cfg: ConnectionConfig) -> S3Backend {
        S3Backend { cfg, agent: http_agent() }
    }

    fn endpoint(&self) -> (String, String) {
        let h = self.cfg.host.trim_end_matches('/');
        if let Some(rest) = h.strip_prefix("https://") {
            (format!("https://{rest}"), rest.to_string())
        } else if let Some(rest) = h.strip_prefix("http://") {
            (format!("http://{rest}"), rest.to_string())
        } else {
            (format!("https://{h}"), h.to_string())
        }
    }

    fn region(&self) -> &str {
        if self.cfg.extra.is_empty() { "auto" } else { &self.cfg.extra }
    }

    fn sign(&self, method: &str, canonical_uri: &str, canonical_query: &str, payload_hash: &str) -> (String, String) {
        let now = Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();
        let (_, host) = self.endpoint();
        let region = self.region();

        let canonical_headers = format!("host:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n");
        let signed_headers = "host;x-amz-content-sha256;x-amz-date";
        let canonical_request = format!("{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
        let scope = format!("{date_stamp}/{region}/s3/aws4_request");
        let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", sha256_hex(canonical_request.as_bytes()));

        let k_date = hmac_sha256(format!("AWS4{}", self.cfg.secret).as_bytes(), date_stamp.as_bytes());
        let k_region = hmac_sha256(&k_date, region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let sig = hex_encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={sig}",
            self.cfg.username
        );
        (amz_date, auth)
    }
}

impl VfsBackend for S3Backend {
    fn list(&mut self, path: &str) -> VfsResult<Vec<Entry>> {
        let (base, _) = self.endpoint();
        let bucket = self.cfg.share_or_bucket.trim_matches('/');
        let prefix = path.trim_matches('/');
        let prefix_slash = if prefix.is_empty() { String::new() } else { format!("{prefix}/") };
        let uri = format!("/{bucket}");
        let query = format!(
            "delimiter=%2F&list-type=2&prefix={}",
            utf8_percent_encode(&prefix_slash, NON_ALPHANUMERIC)
        );
        let empty_hash = sha256_hex(b"");
        let (amz_date, auth) = self.sign("GET", &uri, &query, &empty_hash);
        let mut resp = self
            .agent
            .get(&format!("{base}{uri}?{query}"))
            .header("x-amz-date", &amz_date)
            .header("x-amz-content-sha256", &empty_hash)
            .header("Authorization", &auth)
            .call()
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() == 403 {
            return Err(VfsError::Auth("S3 Access Denied".into()));
        }
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("S3 List HTTP {}", resp.status().as_u16())));
        }
        let xml = resp.body_mut().read_to_string().map_err(|e| VfsError::Protocol(e.to_string()))?;
        Ok(parse_s3_list(&xml, &prefix_slash))
    }

    fn mkdir(&mut self, path: &str) -> VfsResult<()> {
        let marker = format!("{}/", path.trim_matches('/'));
        self.write_stream(&marker, &mut std::io::empty(), Some(0))?;
        Ok(())
    }

    fn delete(&mut self, path: &str, _is_dir: bool) -> VfsResult<()> {
        let (base, _) = self.endpoint();
        let bucket = self.cfg.share_or_bucket.trim_matches('/');
        let key = path.trim_start_matches('/');
        let uri = format!("/{bucket}/{key}");
        let empty_hash = sha256_hex(b"");
        let (amz_date, auth) = self.sign("DELETE", &uri, "", &empty_hash);
        let resp = self
            .agent
            .delete(&format!("{base}{uri}"))
            .header("x-amz-date", &amz_date)
            .header("x-amz-content-sha256", &empty_hash)
            .header("Authorization", &auth)
            .call()
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("S3 DELETE HTTP {}", resp.status().as_u16())));
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> VfsResult<()> {
        let (mut r, sz) = self.read_stream(from)?;
        self.write_stream(to, &mut r, Some(sz))?;
        self.delete(from, false)
    }

    fn read_stream(&mut self, path: &str) -> VfsResult<(Box<dyn Read + Send>, u64)> {
        let (base, _) = self.endpoint();
        let bucket = self.cfg.share_or_bucket.trim_matches('/');
        let key = path.trim_start_matches('/');
        let uri = format!("/{bucket}/{key}");
        let empty_hash = sha256_hex(b"");
        let (amz_date, auth) = self.sign("GET", &uri, "", &empty_hash);
        let resp = self
            .agent
            .get(&format!("{base}{uri}"))
            .header("x-amz-date", &amz_date)
            .header("x-amz-content-sha256", &empty_hash)
            .header("Authorization", &auth)
            .call()
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("S3 GET HTTP {}", resp.status().as_u16())));
        }
        let len = resp.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|s| s.parse().ok()).unwrap_or(0);
        Ok((Box::new(resp.into_body().into_reader()), len))
    }

    fn write_stream(&mut self, path: &str, reader: &mut dyn Read, _size_hint: Option<u64>) -> VfsResult<u64> {
        let (base, _) = self.endpoint();
        let bucket = self.cfg.share_or_bucket.trim_matches('/');
        let key = path.trim_start_matches('/');
        let uri = format!("/{bucket}/{key}");
        let mut data = Vec::new();
        let n = reader.read_to_end(&mut data)?;
        let hash = sha256_hex(&data);
        let (amz_date, auth) = self.sign("PUT", &uri, "", &hash);
        let resp = self
            .agent
            .put(&format!("{base}{uri}"))
            .header("x-amz-date", &amz_date)
            .header("x-amz-content-sha256", &hash)
            .header("Authorization", &auth)
            .send(&data[..])
            .map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("S3 PUT HTTP {}", resp.status().as_u16())));
        }
        Ok(n as u64)
    }
}

fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&Sha256::digest(data))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC key");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

pub fn parse_s3_list(xml: &str, prefix: &str) -> Vec<Entry> {
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    let mut tag = String::new();
    let mut in_contents = false;
    let mut in_prefix = false;
    let mut key = String::new();
    let mut size = 0u64;
    let mut modified = 0i64;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                if name == "Contents" {
                    in_contents = true;
                    key.clear();
                    size = 0;
                    modified = 0;
                } else if name == "CommonPrefixes" {
                    in_prefix = true;
                    key.clear();
                } else {
                    tag = name;
                }
            }
            Ok(Event::Text(e)) => {
                let txt = e.unescape().map(|s| s.into_owned()).unwrap_or_default();
                let t = txt.trim();
                if in_contents {
                    match tag.as_str() {
                        "Key" => key.push_str(t),
                        "Size" => size = t.parse().unwrap_or(0),
                        "LastModified" => modified = chrono::DateTime::parse_from_rfc3339(t).map_or(0, |d| d.timestamp()),
                        _ => {}
                    }
                } else if in_prefix && tag == "Prefix" {
                    key.push_str(t);
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                if name == "Contents" {
                    in_contents = false;
                    let rel = key.strip_prefix(prefix).unwrap_or(&key).trim_matches('/');
                    if !rel.is_empty() && !key.ends_with('/') {
                        out.push(Entry::new(rel.to_string(), format!("/{key}"), false, size, modified));
                    }
                } else if name == "CommonPrefixes" {
                    in_prefix = false;
                    let rel = key.strip_prefix(prefix).unwrap_or(&key).trim_matches('/');
                    if !rel.is_empty() {
                        out.push(Entry::new(rel.to_string(), format!("/{}", key.trim_end_matches('/')), true, 0, 0));
                    }
                }
                tag.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_s3_list_objects_v2() {
        let xml = r#"<ListBucketResult>
            <CommonPrefixes><Prefix>photos/</Prefix></CommonPrefixes>
            <Contents><Key>readme.txt</Key><Size>128</Size></Contents>
        </ListBucketResult>"#;
        let items = parse_s3_list(xml, "");
        assert_eq!(items.len(), 2);
        assert!(items[0].is_dir && items[0].name == "photos");
        assert!(!items[1].is_dir && items[1].name == "readme.txt" && items[1].size == 128);
    }
}
