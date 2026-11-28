//! Pure-Rust WebDAV client (Nextcloud, OwnCloud, Synology, Caddy/Nginx WebDAV)
//! built on pooled `ureq` + `rustls` and streaming `quick-xml` parsing.

use std::io::Read;

use base64::Engine;
use files_core::model::{ConnectionConfig, Entry};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use quick_xml::Reader;
use quick_xml::events::Event;

use crate::{VfsBackend, VfsError, VfsResult, http_agent};

const PATH_ENCODE: &AsciiSet = &CONTROLS.add(b' ').add(b'#').add(b'?').add(b'%').add(b'[').add(b']');

pub struct WebDavBackend {
    cfg: ConnectionConfig,
    agent: ureq::Agent,
}

impl WebDavBackend {
    pub fn new(cfg: ConnectionConfig) -> WebDavBackend {
        WebDavBackend { cfg, agent: http_agent() }
    }

    fn base_url(&self) -> String {
        let h = self.cfg.host.trim_end_matches('/');
        if h.starts_with("http://") || h.starts_with("https://") {
            h.to_string()
        } else {
            let scheme = if self.cfg.tls { "https" } else { "http" };
            let default_port = if self.cfg.tls { 443 } else { 80 };
            if self.cfg.port != 0 && self.cfg.port != default_port {
                format!("{scheme}://{h}:{}", self.cfg.port)
            } else {
                format!("{scheme}://{h}")
            }
        }
    }

    fn full_url(&self, path: &str) -> String {
        let base = self.base_url();
        let prefix = self.cfg.share_or_bucket.trim_matches('/');
        let rel = path.trim_matches('/');
        let combined = match (prefix.is_empty(), rel.is_empty()) {
            (true, true) => String::new(),
            (false, true) => format!("/{prefix}"),
            (true, false) => format!("/{rel}"),
            (false, false) => format!("/{prefix}/{rel}"),
        };
        let encoded = utf8_percent_encode(&combined, PATH_ENCODE).to_string();
        format!("{base}{encoded}")
    }

    fn auth_header(&self) -> Option<String> {
        if self.cfg.username.is_empty() && self.cfg.secret.is_empty() {
            return None;
        }
        let creds = format!("{}:{}", self.cfg.username, self.cfg.secret);
        Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(creds)))
    }
}

impl VfsBackend for WebDavBackend {
    fn list(&mut self, path: &str) -> VfsResult<Vec<Entry>> {
        let url = format!("{}/", self.full_url(path).trim_end_matches('/'));
        let body = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:getcontentlength/><d:getlastmodified/></d:prop></d:propfind>"#;
        let mut builder = ureq::http::Request::builder()
            .method("PROPFIND")
            .uri(&url)
            .header("Depth", "1")
            .header("Content-Type", "application/xml");
        if let Some(auth) = self.auth_header() {
            builder = builder.header("Authorization", auth);
        }
        let req = builder.body(body).map_err(|e| VfsError::Protocol(e.to_string()))?;
        let mut resp = self.agent.run(req).map_err(|e| VfsError::Protocol(format!("WebDAV PROPFIND: {e}")))?;
        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            return Err(VfsError::Auth(format!("HTTP {status}")));
        }
        if status >= 400 {
            return Err(VfsError::Protocol(format!("WebDAV HTTP {status}")));
        }
        let xml = resp.body_mut().read_to_string().map_err(|e| VfsError::Protocol(e.to_string()))?;
        Ok(parse_propfind(&xml, path))
    }

    fn mkdir(&mut self, path: &str) -> VfsResult<()> {
        let url = self.full_url(path);
        let mut builder = ureq::http::Request::builder().method("MKCOL").uri(&url);
        if let Some(auth) = self.auth_header() {
            builder = builder.header("Authorization", auth);
        }
        let req = builder.body(()).map_err(|e| VfsError::Protocol(e.to_string()))?;
        let resp = self.agent.run(req).map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("MKCOL HTTP {}", resp.status().as_u16())));
        }
        Ok(())
    }

    fn delete(&mut self, path: &str, _is_dir: bool) -> VfsResult<()> {
        let url = self.full_url(path);
        let mut req = self.agent.delete(&url);
        if let Some(auth) = self.auth_header() {
            req = req.header("Authorization", &auth);
        }
        let resp = req.call().map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("DELETE HTTP {}", resp.status().as_u16())));
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> VfsResult<()> {
        let src = self.full_url(from);
        let dst = self.full_url(to);
        let mut builder = ureq::http::Request::builder()
            .method("MOVE")
            .uri(&src)
            .header("Destination", &dst)
            .header("Overwrite", "T");
        if let Some(auth) = self.auth_header() {
            builder = builder.header("Authorization", auth);
        }
        let req = builder.body(()).map_err(|e| VfsError::Protocol(e.to_string()))?;
        let resp = self.agent.run(req).map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("MOVE HTTP {}", resp.status().as_u16())));
        }
        Ok(())
    }

    fn read_stream(&mut self, path: &str) -> VfsResult<(Box<dyn Read + Send>, u64)> {
        let url = self.full_url(path);
        let mut req = self.agent.get(&url);
        if let Some(auth) = self.auth_header() {
            req = req.header("Authorization", &auth);
        }
        let resp = req.call().map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("GET HTTP {}", resp.status().as_u16())));
        }
        let len = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        Ok((Box::new(resp.into_body().into_reader()), len))
    }

    fn write_stream(&mut self, path: &str, reader: &mut dyn Read, _size_hint: Option<u64>) -> VfsResult<u64> {
        let url = self.full_url(path);
        let mut buf = Vec::new();
        let n = reader.read_to_end(&mut buf)?;
        let mut req = self.agent.put(&url).header("Content-Type", "application/octet-stream");
        if let Some(auth) = self.auth_header() {
            req = req.header("Authorization", &auth);
        }
        let resp = req.send(&buf[..]).map_err(|e| VfsError::Protocol(e.to_string()))?;
        if resp.status().as_u16() >= 400 {
            return Err(VfsError::Protocol(format!("PUT HTTP {}", resp.status().as_u16())));
        }
        Ok(n as u64)
    }
}

pub fn parse_propfind(xml: &str, requested_path: &str) -> Vec<Entry> {
    let mut reader = Reader::from_str(xml);
    let mut entries = Vec::new();
    let mut in_response = false;
    let mut tag = String::new();
    let mut href = String::new();
    let mut is_dir = false;
    let mut size = 0u64;
    let mut modified = 0i64;
    let mut first = true;

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let local = local_name(e.name().as_ref());
                if local.eq_ignore_ascii_case("response") {
                    in_response = true;
                    href.clear();
                    is_dir = false;
                    size = 0;
                    modified = 0;
                } else if local.eq_ignore_ascii_case("collection") {
                    is_dir = true;
                } else if in_response {
                    tag = local;
                }
            }
            Ok(Event::Empty(e)) => {
                if local_name(e.name().as_ref()).eq_ignore_ascii_case("collection") {
                    is_dir = true;
                }
            }
            Ok(Event::Text(e)) if in_response => {
                let txt = e.unescape().map(|s| s.into_owned()).unwrap_or_default();
                let trimmed = txt.trim();
                if tag.eq_ignore_ascii_case("href") {
                    href.push_str(trimmed);
                } else if tag.eq_ignore_ascii_case("getcontentlength") {
                    size = trimmed.parse().unwrap_or(0);
                } else if tag.eq_ignore_ascii_case("getlastmodified") {
                    modified = chrono::DateTime::parse_from_rfc2822(trimmed).map_or(0, |dt| dt.timestamp());
                }
            }
            Ok(Event::End(e)) => {
                let local = local_name(e.name().as_ref());
                if local.eq_ignore_ascii_case("response") {
                    in_response = false;
                    // First <response> in Depth: 1 PROPFIND is the directory itself.
                    if first {
                        first = false;
                    } else if let Some(entry) = entry_from_href(&href, requested_path, is_dir, size, modified) {
                        entries.push(entry);
                    }
                }
                tag.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    entries
}

fn local_name(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    if let Some((_, n)) = s.rsplit_once(':') {
        n.to_string()
    } else {
        s.into_owned()
    }
}

fn entry_from_href(href: &str, base: &str, is_dir: bool, size: u64, modified: i64) -> Option<Entry> {
    let decoded = percent_decode_str(href).decode_utf8_lossy();
    let trimmed = decoded.trim_end_matches('/');
    let name = trimmed.rsplit_once('/').map_or(trimmed, |(_, n)| n);
    if name.is_empty() {
        return None;
    }
    let full = if base.is_empty() || base == "/" {
        format!("/{name}")
    } else {
        format!("{}/{}", base.trim_end_matches('/'), name)
    };
    Some(Entry::new(name.to_string(), full, is_dir, if is_dir { 0 } else { size }, modified))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_webdav_propfind_xml() {
        let xml = r#"<d:multistatus xmlns:d="DAV:">
            <d:response><d:href>/dav/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat></d:response>
            <d:response><d:href>/dav/Photos/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat></d:response>
            <d:response><d:href>/dav/hello%20world.txt</d:href><d:propstat><d:prop><d:getcontentlength>42</d:getcontentlength></d:prop></d:propstat></d:response>
        </d:multistatus>"#;
        let items = parse_propfind(xml, "/");
        assert_eq!(items.len(), 2);
        assert!(items[0].is_dir && items[0].name == "Photos");
        assert!(!items[1].is_dir && items[1].name == "hello world.txt" && items[1].size == 42);
    }
}
