//! Pure-Rust FTP & FTPS (explicit TLS via `rustls`) client with EPSV/PASV,
//! MLSD/LIST parsing, and 256 KB streaming transfers.

use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use files_core::model::{ConnectionConfig, Entry};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::{STREAM_BUF, VfsBackend, VfsError, VfsResult};

enum FtpStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for FtpStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            FtpStream::Plain(s) => s.read(buf),
            FtpStream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for FtpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            FtpStream::Plain(s) => s.write(buf),
            FtpStream::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            FtpStream::Plain(s) => s.flush(),
            FtpStream::Tls(s) => s.flush(),
        }
    }
}

pub struct FtpBackend {
    cfg: ConnectionConfig,
}

impl FtpBackend {
    pub fn new(cfg: ConnectionConfig) -> FtpBackend {
        FtpBackend { cfg }
    }

    fn tls_config() -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Arc::new(ClientConfig::builder().with_root_certificates(roots).with_no_client_auth())
    }

    fn connect(&self) -> VfsResult<(BufReader<FtpStream>, Option<Arc<ClientConfig>>)> {
        let port = if self.cfg.port == 0 { 21 } else { self.cfg.port };
        let addr = format!("{}:{port}", self.cfg.host)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| VfsError::Protocol(format!("Cannot resolve {}", self.cfg.host)))?;
        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(10))?;
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(30)));

        let mut reader = BufReader::new(FtpStream::Plain(tcp));
        let (code, _) = read_reply(&mut reader)?;
        if code != 220 {
            return Err(VfsError::Protocol(format!("Unexpected FTP banner {code}")));
        }

        let tls_cfg = if self.cfg.tls {
            let (c, _) = cmd(&mut reader, "AUTH TLS")?;
            if c != 234 {
                return Err(VfsError::Auth(format!("AUTH TLS rejected: {c}")));
            }
            let FtpStream::Plain(raw_tcp) = reader.into_inner() else { unreachable!() };
            let cfg = Self::tls_config();
            let sni = ServerName::try_from(self.cfg.host.clone()).map_err(|_| VfsError::Protocol("Invalid TLS host".into()))?;
            let conn = ClientConnection::new(cfg.clone(), sni).map_err(|e| VfsError::Protocol(e.to_string()))?;
            reader = BufReader::new(FtpStream::Tls(Box::new(StreamOwned::new(conn, raw_tcp))));
            let _ = cmd(&mut reader, "PBSZ 0");
            let _ = cmd(&mut reader, "PROT P");
            Some(cfg)
        } else {
            None
        };

        let user = if self.cfg.username.is_empty() { "anonymous" } else { &self.cfg.username };
        let (code, _) = cmd(&mut reader, &format!("USER {user}"))?;
        if code == 331 {
            let (code2, _) = cmd(&mut reader, &format!("PASS {}", self.cfg.secret))?;
            if code2 != 230 {
                return Err(VfsError::Auth(format!("FTP login failed ({code2})")));
            }
        } else if code != 230 {
            return Err(VfsError::Auth(format!("FTP USER rejected ({code})")));
        }
        let _ = cmd(&mut reader, "TYPE I");
        let _ = cmd(&mut reader, "OPTS UTF8 ON");
        Ok((reader, tls_cfg))
    }

    fn open_data(&self, ctrl: &mut BufReader<FtpStream>, tls_cfg: Option<&Arc<ClientConfig>>) -> VfsResult<FtpStream> {
        let port = if let Ok((229, msg)) = cmd(ctrl, "EPSV") {
            parse_epsv_port(&msg)?
        } else {
            let (c, msg) = cmd(ctrl, "PASV")?;
            if c != 227 {
                return Err(VfsError::Protocol(format!("PASV failed: {c} {msg}")));
            }
            parse_pasv_port(&msg)?
        };
        let addr = format!("{}:{port}", self.cfg.host)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| VfsError::Protocol("Cannot resolve FTP data port".into()))?;
        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(10))?;
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(60)));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(60)));
        if let Some(cfg) = tls_cfg {
            let sni = ServerName::try_from(self.cfg.host.clone()).map_err(|_| VfsError::Protocol("Invalid TLS host".into()))?;
            let conn = ClientConnection::new(cfg.clone(), sni).map_err(|e| VfsError::Protocol(e.to_string()))?;
            Ok(FtpStream::Tls(Box::new(StreamOwned::new(conn, tcp))))
        } else {
            Ok(FtpStream::Plain(tcp))
        }
    }

    fn remote_path(&self, path: &str) -> String {
        let base = self.cfg.share_or_bucket.trim_matches('/');
        let rel = path.trim_matches('/');
        match (base.is_empty(), rel.is_empty()) {
            (true, true) => "/".to_string(),
            (false, true) => format!("/{base}"),
            (true, false) => format!("/{rel}"),
            (false, false) => format!("/{base}/{rel}"),
        }
    }
}

impl VfsBackend for FtpBackend {
    fn list(&mut self, path: &str) -> VfsResult<Vec<Entry>> {
        let (mut ctrl, tls) = self.connect()?;
        let rpath = self.remote_path(path);
        let mut data = self.open_data(&mut ctrl, tls.as_ref())?;
        let (code, _) = cmd(&mut ctrl, &format!("MLSD {rpath}"))?;
        let use_mlsd = code == 150 || code == 125;
        if !use_mlsd {
            data = self.open_data(&mut ctrl, tls.as_ref())?;
            let (c2, _) = cmd(&mut ctrl, &format!("LIST {rpath}"))?;
            if c2 != 150 && c2 != 125 {
                return Err(VfsError::Protocol(format!("FTP LIST failed ({c2})")));
            }
        }
        let mut raw = String::new();
        let _ = data.read_to_string(&mut raw);
        drop(data);
        let _ = read_reply(&mut ctrl);
        let _ = cmd(&mut ctrl, "QUIT");
        Ok(if use_mlsd { parse_mlsd(&raw, path) } else { parse_unix_list(&raw, path) })
    }

    fn mkdir(&mut self, path: &str) -> VfsResult<()> {
        let (mut ctrl, _) = self.connect()?;
        let (c, m) = cmd(&mut ctrl, &format!("MKD {}", self.remote_path(path)))?;
        let _ = cmd(&mut ctrl, "QUIT");
        if c >= 400 {
            return Err(VfsError::Protocol(format!("MKD failed: {c} {m}")));
        }
        Ok(())
    }

    fn delete(&mut self, path: &str, is_dir: bool) -> VfsResult<()> {
        let (mut ctrl, _) = self.connect()?;
        let verb = if is_dir { "RMD" } else { "DELE" };
        let (c, m) = cmd(&mut ctrl, &format!("{verb} {}", self.remote_path(path)))?;
        let _ = cmd(&mut ctrl, "QUIT");
        if c >= 400 {
            return Err(VfsError::Protocol(format!("{verb} failed: {c} {m}")));
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> VfsResult<()> {
        let (mut ctrl, _) = self.connect()?;
        let (c1, _) = cmd(&mut ctrl, &format!("RNFR {}", self.remote_path(from)))?;
        if c1 != 350 {
            return Err(VfsError::Protocol(format!("RNFR failed ({c1})")));
        }
        let (c2, m2) = cmd(&mut ctrl, &format!("RNTO {}", self.remote_path(to)))?;
        let _ = cmd(&mut ctrl, "QUIT");
        if c2 >= 400 {
            return Err(VfsError::Protocol(format!("RNTO failed: {c2} {m2}")));
        }
        Ok(())
    }

    fn read_stream(&mut self, path: &str) -> VfsResult<(Box<dyn Read + Send>, u64)> {
        let (mut ctrl, tls) = self.connect()?;
        let rpath = self.remote_path(path);
        let mut data = self.open_data(&mut ctrl, tls.as_ref())?;
        let (c, _) = cmd(&mut ctrl, &format!("RETR {rpath}"))?;
        if c != 150 && c != 125 {
            return Err(VfsError::Protocol(format!("RETR failed ({c})")));
        }
        let mut bytes = Vec::new();
        data.read_to_end(&mut bytes)?;
        drop(data);
        let _ = read_reply(&mut ctrl);
        let _ = cmd(&mut ctrl, "QUIT");
        let len = bytes.len() as u64;
        Ok((Box::new(Cursor::new(bytes)), len))
    }

    fn write_stream(&mut self, path: &str, reader: &mut dyn Read, _size_hint: Option<u64>) -> VfsResult<u64> {
        let (mut ctrl, tls) = self.connect()?;
        let rpath = self.remote_path(path);
        let mut data = self.open_data(&mut ctrl, tls.as_ref())?;
        let (c, _) = cmd(&mut ctrl, &format!("STOR {rpath}"))?;
        if c != 150 && c != 125 {
            return Err(VfsError::Protocol(format!("STOR failed ({c})")));
        }
        let mut buf = vec![0u8; STREAM_BUF];
        let mut total = 0u64;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            data.write_all(&buf[..n])?;
            total += n as u64;
        }
        data.flush()?;
        drop(data);
        let _ = read_reply(&mut ctrl);
        let _ = cmd(&mut ctrl, "QUIT");
        Ok(total)
    }
}

fn cmd(reader: &mut BufReader<FtpStream>, line: &str) -> VfsResult<(u16, String)> {
    reader.get_mut().write_all(format!("{line}\r\n").as_bytes())?;
    reader.get_mut().flush()?;
    read_reply(reader)
}

fn read_reply(reader: &mut BufReader<FtpStream>) -> VfsResult<(u16, String)> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if line.len() < 3 {
        return Err(VfsError::Protocol("Empty FTP reply".into()));
    }
    let code: u16 = line[..3].parse().map_err(|_| VfsError::Protocol(format!("Bad FTP reply: {line}")))?;
    let mut out = line.clone();
    if line.as_bytes().get(3) == Some(&b'-') {
        let end_prefix = format!("{code} ");
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            out.push_str(&line);
            if line.starts_with(&end_prefix) {
                break;
            }
        }
    }
    Ok((code, out))
}

fn parse_epsv_port(msg: &str) -> VfsResult<u16> {
    let start = msg.find("|||").ok_or_else(|| VfsError::Protocol("Bad EPSV reply".into()))? + 3;
    let end = msg[start..].find('|').ok_or_else(|| VfsError::Protocol("Bad EPSV reply".into()))?;
    msg[start..start + end].parse().map_err(|_| VfsError::Protocol("Bad EPSV port".into()))
}

fn parse_pasv_port(msg: &str) -> VfsResult<u16> {
    let start = msg.find('(').ok_or_else(|| VfsError::Protocol("Bad PASV reply".into()))? + 1;
    let end = msg[start..].find(')').ok_or_else(|| VfsError::Protocol("Bad PASV reply".into()))?;
    let nums: Vec<u16> = msg[start..start + end].split(',').filter_map(|s| s.trim().parse().ok()).collect();
    if nums.len() < 6 {
        return Err(VfsError::Protocol("Incomplete PASV reply".into()));
    }
    Ok((nums[4] << 8) | nums[5])
}

pub fn parse_mlsd(raw: &str, base: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let Some((facts, name)) = line.split_once(' ') else { continue };
        let name = name.trim();
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let mut is_dir = false;
        let mut size = 0u64;
        for f in facts.split(';') {
            if let Some((k, v)) = f.split_once('=') {
                if k.eq_ignore_ascii_case("type") {
                    is_dir = v.eq_ignore_ascii_case("dir") || v.eq_ignore_ascii_case("cdir") || v.eq_ignore_ascii_case("pdir");
                } else if k.eq_ignore_ascii_case("size") {
                    size = v.parse().unwrap_or(0);
                }
            }
        }
        let full = if base.is_empty() || base == "/" { format!("/{name}") } else { format!("{}/{name}", base.trim_end_matches('/')) };
        out.push(Entry::new(name.to_string(), full, is_dir, if is_dir { 0 } else { size }, 0));
    }
    out
}

pub fn parse_unix_list(raw: &str, base: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 9 {
            continue;
        }
        let is_dir = parts[0].starts_with('d');
        let size: u64 = parts[4].parse().unwrap_or(0);
        let name = parts[8..].join(" ");
        if name == "." || name == ".." {
            continue;
        }
        let full = if base.is_empty() || base == "/" { format!("/{name}") } else { format!("{}/{name}", base.trim_end_matches('/')) };
        out.push(Entry::new(name, full, is_dir, if is_dir { 0 } else { size }, 0));
    }
    out
}
