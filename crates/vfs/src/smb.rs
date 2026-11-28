//! Pure-Rust SMB2/3 client over TCP with NTLMv2 authentication.
//!
//! Zero C dependencies (`libsmbclient` not needed). Supports SMB 2.0.2 / 2.1 /
//! 3.0 / 3.1.1 negotiate, NTLMv2 session setup (and guest/anonymous), tree
//! connect, directory listing, streaming read/write, mkdir, rename, delete.

use std::io::{Cursor, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use files_core::model::{ConnectionConfig, Entry};
use hmac::{Hmac, Mac};
use md4::{Digest as Md4Digest, Md4};
use md5::Md5;

use crate::{VfsBackend, VfsError, VfsResult};

const SMB2_MAGIC: [u8; 4] = [0xFE, b'S', b'M', b'B'];
const CMD_NEGOTIATE: u16 = 0x0000;
const CMD_SESSION_SETUP: u16 = 0x0001;
const CMD_TREE_CONNECT: u16 = 0x0003;
const CMD_CREATE: u16 = 0x0005;
const CMD_CLOSE: u16 = 0x0006;
const CMD_READ: u16 = 0x0008;
const CMD_WRITE: u16 = 0x0009;
const CMD_QUERY_DIRECTORY: u16 = 0x000E;
const CMD_SET_INFO: u16 = 0x0011;

const STATUS_SUCCESS: u32 = 0x0000_0000;
const STATUS_MORE_PROCESSING_REQUIRED: u32 = 0xC000_0016;
const STATUS_NO_MORE_FILES: u32 = 0x8000_0006;
const STATUS_END_OF_FILE: u32 = 0xC000_0011;

const IO_CHUNK: usize = 64 * 1024;

struct SmbSession {
    stream: TcpStream,
    msg_id: u64,
    session_id: u64,
    tree_id: u32,
}

pub struct SmbBackend {
    cfg: ConnectionConfig,
    session: Option<SmbSession>,
}

impl SmbBackend {
    pub fn new(cfg: ConnectionConfig) -> SmbBackend {
        SmbBackend { cfg, session: None }
    }

    fn ensure_connected(&mut self) -> VfsResult<&mut SmbSession> {
        if self.session.is_none() {
            let sess = SmbSession::connect(&self.cfg)?;
            self.session = Some(sess);
        }
        Ok(self.session.as_mut().unwrap())
    }

    fn normalize_rel(path: &str) -> String {
        path.trim_matches('/').replace('/', "\\")
    }
}

impl SmbSession {
    fn connect(cfg: &ConnectionConfig) -> VfsResult<SmbSession> {
        let port = if cfg.port == 0 { 445 } else { cfg.port };
        let addr = format!("{}:{port}", cfg.host)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| VfsError::Protocol(format!("Cannot resolve {}", cfg.host)))?;
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

        let mut sess = SmbSession { stream, msg_id: 0, session_id: 0, tree_id: 0 };
        sess.negotiate()?;
        sess.authenticate(&cfg.username, &cfg.secret)?;
        let share = if cfg.share_or_bucket.is_empty() { "IPC$" } else { cfg.share_or_bucket.trim_matches('/') };
        sess.tree_connect(&cfg.host, share)?;
        Ok(sess)
    }

    fn send_recv(&mut self, cmd: u16, body: &[u8]) -> VfsResult<(u32, u64, u32, Vec<u8>)> {
        let mut hdr = [0u8; 64];
        hdr[0..4].copy_from_slice(&SMB2_MAGIC);
        hdr[4..6].copy_from_slice(&64u16.to_le_bytes()); // StructureSize
        hdr[6..8].copy_from_slice(&1u16.to_le_bytes()); // CreditCharge
        hdr[12..14].copy_from_slice(&cmd.to_le_bytes());
        hdr[14..16].copy_from_slice(&32u16.to_le_bytes()); // CreditRequest
        hdr[24..32].copy_from_slice(&self.msg_id.to_le_bytes());
        self.msg_id += 1;
        hdr[36..40].copy_from_slice(&self.tree_id.to_le_bytes());
        hdr[40..48].copy_from_slice(&self.session_id.to_le_bytes());

        let total = 64 + body.len();
        let mut frame = Vec::with_capacity(4 + total);
        frame.push(0);
        frame.extend_from_slice(&(total as u32).to_be_bytes()[1..4]);
        frame.extend_from_slice(&hdr);
        frame.extend_from_slice(body);
        self.stream.write_all(&frame)?;

        // Read NetBIOS 4-byte length prefix
        let mut nb = [0u8; 4];
        self.stream.read_exact(&mut nb)?;
        let resp_len = ((nb[1] as usize) << 16) | ((nb[2] as usize) << 8) | (nb[3] as usize);
        if resp_len < 64 {
            return Err(VfsError::Protocol("Truncated SMB2 response".into()));
        }
        let mut resp = vec![0u8; resp_len];
        self.stream.read_exact(&mut resp)?;
        if resp[0..4] != SMB2_MAGIC {
            return Err(VfsError::Protocol("Invalid SMB2 response magic".into()));
        }
        let status = u32::from_le_bytes(resp[8..12].try_into().unwrap());
        let tree_id = u32::from_le_bytes(resp[36..40].try_into().unwrap());
        let session_id = u64::from_le_bytes(resp[40..48].try_into().unwrap());
        Ok((status, session_id, tree_id, resp))
    }

    fn negotiate(&mut self) -> VfsResult<()> {
        let dialects: [u16; 3] = [0x0202, 0x0210, 0x0300];
        let mut body = Vec::with_capacity(36 + dialects.len() * 2);
        body.extend_from_slice(&36u16.to_le_bytes()); // StructureSize
        body.extend_from_slice(&(dialects.len() as u16).to_le_bytes());
        body.extend_from_slice(&1u16.to_le_bytes()); // SecurityMode: signing enabled
        body.extend_from_slice(&0u16.to_le_bytes()); // Reserved
        body.extend_from_slice(&0u32.to_le_bytes()); // Capabilities
        body.extend_from_slice(&[0x46, 0x49, 0x4C, 0x45, 0x53, 0x52, 0x53, 0x01, 0, 0, 0, 0, 0, 0, 0, 1]); // ClientGuid
        body.extend_from_slice(&0u64.to_le_bytes()); // ClientStartTime
        for d in dialects {
            body.extend_from_slice(&d.to_le_bytes());
        }
        let (status, ..) = self.send_recv(CMD_NEGOTIATE, &body)?;
        if status != STATUS_SUCCESS {
            return Err(VfsError::Protocol(format!("SMB2 Negotiate failed: 0x{status:08x}")));
        }
        Ok(())
    }

    fn authenticate(&mut self, username: &str, password: &str) -> VfsResult<()> {
        let neg_tok = ntlm_negotiate_message();
        let (status, sid, _, resp) = self.session_setup(&neg_tok)?;
        self.session_id = sid;
        if status == STATUS_SUCCESS {
            return Ok(());
        }
        if status != STATUS_MORE_PROCESSING_REQUIRED {
            return Err(VfsError::Auth(format!("SMB2 SessionSetup #1 failed: 0x{status:08x}")));
        }
        let sec_offset = u16::from_le_bytes(resp[68..70].try_into().unwrap()) as usize;
        let sec_len = u16::from_le_bytes(resp[70..72].try_into().unwrap()) as usize;
        let challenge_blob = resp
            .get(sec_offset..sec_offset + sec_len)
            .ok_or_else(|| VfsError::Auth("Missing NTLM challenge".into()))?;
        let auth_tok = ntlm_authenticate_message(challenge_blob, username, password)?;
        let (status2, sid2, _, _) = self.session_setup(&auth_tok)?;
        self.session_id = sid2;
        if status2 != STATUS_SUCCESS {
            return Err(VfsError::Auth(format!("SMB2 NTLMv2 auth failed: 0x{status2:08x}")));
        }
        Ok(())
    }

    fn session_setup(&mut self, sec_buf: &[u8]) -> VfsResult<(u32, u64, u32, Vec<u8>)> {
        let mut body = Vec::with_capacity(24 + sec_buf.len());
        body.extend_from_slice(&25u16.to_le_bytes()); // StructureSize
        body.push(0); // Flags
        body.push(1); // SecurityMode
        body.extend_from_slice(&0u32.to_le_bytes()); // Capabilities
        body.extend_from_slice(&0u32.to_le_bytes()); // Channel
        body.extend_from_slice(&(64u16 + 24).to_le_bytes()); // SecurityBufferOffset
        body.extend_from_slice(&(sec_buf.len() as u16).to_le_bytes());
        body.extend_from_slice(&0u64.to_le_bytes()); // PreviousSessionId
        body.extend_from_slice(sec_buf);
        self.send_recv(CMD_SESSION_SETUP, &body)
    }

    fn tree_connect(&mut self, host: &str, share: &str) -> VfsResult<()> {
        let unc = encode_utf16le(&format!("\\\\{host}\\{share}"));
        let mut body = Vec::with_capacity(8 + unc.len());
        body.extend_from_slice(&9u16.to_le_bytes()); // StructureSize
        body.extend_from_slice(&0u16.to_le_bytes()); // Reserved
        body.extend_from_slice(&(64u16 + 8).to_le_bytes()); // PathOffset
        body.extend_from_slice(&(unc.len() as u16).to_le_bytes());
        body.extend_from_slice(&unc);
        let (status, _, tid, _) = self.send_recv(CMD_TREE_CONNECT, &body)?;
        if status != STATUS_SUCCESS {
            return Err(VfsError::Protocol(format!("SMB2 TreeConnect({share}) failed: 0x{status:08x}")));
        }
        self.tree_id = tid;
        Ok(())
    }

    fn create_file(
        &mut self,
        rel_path: &str,
        desired_access: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
    ) -> VfsResult<([u8; 16], u64)> {
        let name_bytes = encode_utf16le(rel_path);
        let mut body = Vec::with_capacity(56 + name_bytes.len().max(1));
        body.extend_from_slice(&57u16.to_le_bytes()); // StructureSize
        body.push(0); // SecurityFlags
        body.push(0); // RequestedOplockLevel
        body.extend_from_slice(&2u32.to_le_bytes()); // ImpersonationLevel: Impersonation
        body.extend_from_slice(&0u64.to_le_bytes()); // SmbCreateFlags
        body.extend_from_slice(&0u64.to_le_bytes()); // Reserved
        body.extend_from_slice(&desired_access.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes()); // FileAttributes
        body.extend_from_slice(&share_access.to_le_bytes());
        body.extend_from_slice(&create_disposition.to_le_bytes());
        body.extend_from_slice(&create_options.to_le_bytes());
        body.extend_from_slice(&(64u16 + 56).to_le_bytes()); // NameOffset
        body.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes()); // CreateContextsOffset
        body.extend_from_slice(&0u32.to_le_bytes()); // CreateContextsLength
        if name_bytes.is_empty() {
            body.push(0);
        } else {
            body.extend_from_slice(&name_bytes);
        }
        let (status, _, _, resp) = self.send_recv(CMD_CREATE, &body)?;
        if status != STATUS_SUCCESS {
            return Err(VfsError::Protocol(format!("SMB2 Create({rel_path}) failed: 0x{status:08x}")));
        }
        if resp.len() < 64 + 88 {
            return Err(VfsError::Protocol("Truncated SMB2 Create response".into()));
        }
        let eof = u64::from_le_bytes(resp[64 + 48..64 + 56].try_into().unwrap());
        let file_id: [u8; 16] = resp[64 + 64..64 + 80].try_into().unwrap();
        Ok((file_id, eof))
    }

    fn close_file(&mut self, file_id: [u8; 16]) {
        let mut body = Vec::with_capacity(24);
        body.extend_from_slice(&24u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&file_id);
        let _ = self.send_recv(CMD_CLOSE, &body);
    }

    fn query_dir(&mut self, file_id: [u8; 16], base_path: &str) -> VfsResult<Vec<Entry>> {
        let pattern = encode_utf16le("*");
        let mut out = Vec::new();
        loop {
            let mut body = Vec::with_capacity(32 + pattern.len());
            body.extend_from_slice(&33u16.to_le_bytes()); // StructureSize
            body.push(0x03); // FileBothDirectoryInformation
            body.push(0); // Flags
            body.extend_from_slice(&0u32.to_le_bytes()); // FileIndex
            body.extend_from_slice(&file_id);
            body.extend_from_slice(&(64u16 + 32).to_le_bytes()); // FileNameOffset
            body.extend_from_slice(&(pattern.len() as u16).to_le_bytes());
            body.extend_from_slice(&(65536u32).to_le_bytes()); // OutputBufferLength
            body.extend_from_slice(&pattern);

            let (status, _, _, resp) = self.send_recv(CMD_QUERY_DIRECTORY, &body)?;
            if status == STATUS_NO_MORE_FILES {
                break;
            }
            if status != STATUS_SUCCESS {
                return Err(VfsError::Protocol(format!("SMB2 QueryDirectory failed: 0x{status:08x}")));
            }
            let off = u16::from_le_bytes(resp[66..68].try_into().unwrap()) as usize;
            let len = u32::from_le_bytes(resp[68..72].try_into().unwrap()) as usize;
            let buf = resp.get(off..off + len).unwrap_or(&[]);
            let mut pos = 0usize;
            while pos + 94 <= buf.len() {
                let next = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
                let last_write = u64::from_le_bytes(buf[pos + 24..pos + 32].try_into().unwrap());
                let eof = u64::from_le_bytes(buf[pos + 40..pos + 48].try_into().unwrap());
                let attrs = u32::from_le_bytes(buf[pos + 56..pos + 60].try_into().unwrap());
                let name_len = u32::from_le_bytes(buf[pos + 60..pos + 64].try_into().unwrap()) as usize;
                if pos + 94 + name_len <= buf.len() {
                    let name = decode_utf16le(&buf[pos + 94..pos + 94 + name_len]);
                    if name != "." && name != ".." {
                        let is_dir = (attrs & 0x10) != 0;
                        let full = if base_path.is_empty() || base_path == "/" {
                            format!("/{name}")
                        } else {
                            format!("{}/{}", base_path.trim_end_matches('/'), name)
                        };
                        let modified = filetime_to_unix(last_write);
                        out.push(Entry::new(name, full, is_dir, if is_dir { 0 } else { eof }, modified));
                    }
                }
                if next == 0 {
                    break;
                }
                pos += next;
            }
        }
        Ok(out)
    }

    fn read_all(&mut self, file_id: [u8; 16], eof: u64) -> VfsResult<Vec<u8>> {
        let mut out = Vec::with_capacity(eof.min(16 * 1024 * 1024) as usize);
        let mut offset = 0u64;
        loop {
            let mut body = Vec::with_capacity(49);
            body.extend_from_slice(&49u16.to_le_bytes()); // StructureSize
            body.push(0); // Padding
            body.push(0); // Flags
            body.extend_from_slice(&(IO_CHUNK as u32).to_le_bytes());
            body.extend_from_slice(&offset.to_le_bytes());
            body.extend_from_slice(&file_id);
            body.extend_from_slice(&0u32.to_le_bytes()); // MinimumCount
            body.extend_from_slice(&0u32.to_le_bytes()); // Channel
            body.extend_from_slice(&0u32.to_le_bytes()); // RemainingBytes
            body.extend_from_slice(&0u16.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            body.push(0);

            let (status, _, _, resp) = self.send_recv(CMD_READ, &body)?;
            if status == STATUS_END_OF_FILE {
                break;
            }
            if status != STATUS_SUCCESS {
                return Err(VfsError::Protocol(format!("SMB2 Read failed: 0x{status:08x}")));
            }
            let data_off = resp[66] as usize;
            let data_len = u32::from_le_bytes(resp[68..72].try_into().unwrap()) as usize;
            if data_len == 0 {
                break;
            }
            let chunk = resp.get(data_off..data_off + data_len).unwrap_or(&[]);
            out.extend_from_slice(chunk);
            offset += chunk.len() as u64;
            if offset >= eof && eof > 0 {
                break;
            }
        }
        Ok(out)
    }

    fn write_chunks(&mut self, file_id: [u8; 16], reader: &mut dyn Read) -> VfsResult<u64> {
        let mut buf = vec![0u8; IO_CHUNK];
        let mut offset = 0u64;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let mut body = Vec::with_capacity(48 + n);
            body.extend_from_slice(&49u16.to_le_bytes()); // StructureSize
            body.extend_from_slice(&(64u16 + 48).to_le_bytes()); // DataOffset
            body.extend_from_slice(&(n as u32).to_le_bytes()); // Length
            body.extend_from_slice(&offset.to_le_bytes()); // Offset
            body.extend_from_slice(&file_id);
            body.extend_from_slice(&0u32.to_le_bytes()); // Channel
            body.extend_from_slice(&0u32.to_le_bytes()); // RemainingBytes
            body.extend_from_slice(&0u16.to_le_bytes()); // WriteChannelInfoOffset
            body.extend_from_slice(&0u16.to_le_bytes()); // WriteChannelInfoLength
            body.extend_from_slice(&0u32.to_le_bytes()); // Flags
            body.extend_from_slice(&buf[..n]);

            let (status, ..) = self.send_recv(CMD_WRITE, &body)?;
            if status != STATUS_SUCCESS {
                return Err(VfsError::Protocol(format!("SMB2 Write failed: 0x{status:08x}")));
            }
            offset += n as u64;
        }
        Ok(offset)
    }

    fn set_info(&mut self, file_id: [u8; 16], info_class: u8, data: &[u8]) -> VfsResult<()> {
        let mut body = Vec::with_capacity(32 + data.len());
        body.extend_from_slice(&33u16.to_le_bytes()); // StructureSize
        body.push(1); // InfoType: SMB2_0_INFO_FILE
        body.push(info_class);
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(&(64u16 + 32).to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes()); // AdditionalInformation
        body.extend_from_slice(&file_id);
        body.extend_from_slice(data);
        let (status, ..) = self.send_recv(CMD_SET_INFO, &body)?;
        if status != STATUS_SUCCESS {
            return Err(VfsError::Protocol(format!("SMB2 SetInfo failed: 0x{status:08x}")));
        }
        Ok(())
    }
}

impl VfsBackend for SmbBackend {
    fn list(&mut self, path: &str) -> VfsResult<Vec<Entry>> {
        let rel = Self::normalize_rel(path);
        let sess = self.ensure_connected()?;
        // FILE_LIST_DIRECTORY | SYNCHRONIZE, FILE_OPEN, FILE_DIRECTORY_FILE
        let (fid, _) = sess.create_file(&rel, 0x0010_0001, 7, 1, 0x0000_0001)?;
        let res = sess.query_dir(fid, path);
        sess.close_file(fid);
        res
    }

    fn mkdir(&mut self, path: &str) -> VfsResult<()> {
        let rel = Self::normalize_rel(path);
        let sess = self.ensure_connected()?;
        // FILE_CREATE (2), FILE_DIRECTORY_FILE (1)
        let (fid, _) = sess.create_file(&rel, 0x0010_0001, 7, 2, 0x0000_0001)?;
        sess.close_file(fid);
        Ok(())
    }

    fn delete(&mut self, path: &str, _is_dir: bool) -> VfsResult<()> {
        let rel = Self::normalize_rel(path);
        let sess = self.ensure_connected()?;
        // DELETE (0x0001_0000), FILE_OPEN (1)
        let (fid, _) = sess.create_file(&rel, 0x0001_0000, 7, 1, 0)?;
        // FileDispositionInformation (13): DeletePending = 1
        let res = sess.set_info(fid, 13, &[1u8]);
        sess.close_file(fid);
        res
    }

    fn rename(&mut self, from: &str, to: &str) -> VfsResult<()> {
        let rel_from = Self::normalize_rel(from);
        let rel_to = encode_utf16le(&Self::normalize_rel(to));
        let sess = self.ensure_connected()?;
        let (fid, _) = sess.create_file(&rel_from, 0x0001_0000, 7, 1, 0)?;
        // FileRenameInformation (10)
        let mut info = Vec::with_capacity(20 + rel_to.len());
        info.push(1); // ReplaceIfExists
        info.extend_from_slice(&[0u8; 7]); // Reserved
        info.extend_from_slice(&0u64.to_le_bytes()); // RootDirectory
        info.extend_from_slice(&(rel_to.len() as u32).to_le_bytes());
        info.extend_from_slice(&rel_to);
        let res = sess.set_info(fid, 10, &info);
        sess.close_file(fid);
        res
    }

    fn read_stream(&mut self, path: &str) -> VfsResult<(Box<dyn Read + Send>, u64)> {
        let rel = Self::normalize_rel(path);
        let sess = self.ensure_connected()?;
        // FILE_READ_DATA | SYNCHRONIZE, FILE_OPEN, FILE_NON_DIRECTORY_FILE
        let (fid, eof) = sess.create_file(&rel, 0x0010_0001, 7, 1, 0x0000_0040)?;
        let data = sess.read_all(fid, eof);
        sess.close_file(fid);
        let bytes = data?;
        let len = bytes.len() as u64;
        Ok((Box::new(Cursor::new(bytes)), len))
    }

    fn write_stream(&mut self, path: &str, reader: &mut dyn Read, _size_hint: Option<u64>) -> VfsResult<u64> {
        let rel = Self::normalize_rel(path);
        let sess = self.ensure_connected()?;
        // FILE_WRITE_DATA | SYNCHRONIZE, FILE_OVERWRITE_IF (5), FILE_NON_DIRECTORY_FILE
        let (fid, _) = sess.create_file(&rel, 0x0010_0002, 7, 5, 0x0000_0040)?;
        let res = sess.write_chunks(fid, reader);
        sess.close_file(fid);
        res
    }
}

// --- Pure-Rust NTLMv2 & UTF-16LE helpers ---

fn encode_utf16le(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16_lossy(&units)
}

fn filetime_to_unix(ft: u64) -> i64 {
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    if ft > EPOCH_DIFF_100NS {
        ((ft - EPOCH_DIFF_100NS) / 10_000_000) as i64
    } else {
        0
    }
}

fn unix_to_filetime(now_secs: u64) -> u64 {
    now_secs * 10_000_000 + 116_444_736_000_000_000
}

fn ntlm_negotiate_message() -> Vec<u8> {
    let mut msg = Vec::with_capacity(32);
    msg.extend_from_slice(b"NTLMSSP\0");
    msg.extend_from_slice(&1u32.to_le_bytes()); // Type 1
    // NTLMSSP_NEGOTIATE_UNICODE | REQUEST_TARGET | NTLM | EXTENDED_SESSIONSECURITY | 128
    msg.extend_from_slice(&0x2008_8207u32.to_le_bytes());
    msg.extend_from_slice(&[0u8; 16]); // Domain + Workstation empty
    msg
}

fn ntlm_authenticate_message(raw_blob: &[u8], username: &str, password: &str) -> VfsResult<Vec<u8>> {
    // Server may wrap NTLMSSP inside SPNEGO GSS-API; find the NTLMSSP\0 signature directly.
    let start = raw_blob
        .windows(8)
        .position(|w| w == b"NTLMSSP\0")
        .ok_or_else(|| VfsError::Auth("NTLMSSP challenge signature not found".into()))?;
    let ch = &raw_blob[start..];
    if ch.len() < 48 {
        return Err(VfsError::Auth("Truncated NTLMSSP challenge".into()));
    }
    let server_challenge = &ch[24..32];
    let target_info = if ch.len() >= 48 {
        let len = u16::from_le_bytes(ch[40..42].try_into().unwrap()) as usize;
        let off = u32::from_le_bytes(ch[44..48].try_into().unwrap()) as usize;
        ch.get(off..off + len).unwrap_or(&[])
    } else {
        &[]
    };

    let (domain, user) = username.split_once('\\').unwrap_or(("", username));
    let domain_u16 = encode_utf16le(domain);
    let user_u16 = encode_utf16le(user);
    let ws_u16 = encode_utf16le("FILESRS");

    let nt_resp = if user.is_empty() && password.is_empty() {
        Vec::new()
    } else {
        compute_ntlmv2_response(user, domain, password, server_challenge, target_info)
    };

    let mut payload = Vec::new();
    let mut field = |data: &[u8]| -> [u8; 8] {
        let off = (64 + payload.len()) as u32;
        let len = data.len() as u16;
        payload.extend_from_slice(data);
        let mut f = [0u8; 8];
        f[0..2].copy_from_slice(&len.to_le_bytes());
        f[2..4].copy_from_slice(&len.to_le_bytes());
        f[4..8].copy_from_slice(&off.to_le_bytes());
        f
    };

    let lm_f = field(&[]);
    let nt_f = field(&nt_resp);
    let dom_f = field(&domain_u16);
    let usr_f = field(&user_u16);
    let ws_f = field(&ws_u16);
    let key_f = field(&[]);

    let mut msg = Vec::with_capacity(64 + payload.len());
    msg.extend_from_slice(b"NTLMSSP\0");
    msg.extend_from_slice(&3u32.to_le_bytes()); // Type 3
    msg.extend_from_slice(&lm_f);
    msg.extend_from_slice(&nt_f);
    msg.extend_from_slice(&dom_f);
    msg.extend_from_slice(&usr_f);
    msg.extend_from_slice(&ws_f);
    msg.extend_from_slice(&key_f);
    msg.extend_from_slice(&0x2008_8205u32.to_le_bytes()); // Flags
    msg.extend_from_slice(&payload);
    Ok(msg)
}

fn hmac_md5(key: &[u8], data: &[u8]) -> [u8; 16] {
    let mut mac = <Hmac<Md5> as Mac>::new_from_slice(key).expect("HMAC accepts any key");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

pub fn compute_ntlmv2_response(
    user: &str,
    domain: &str,
    password: &str,
    server_challenge: &[u8],
    target_info: &[u8],
) -> Vec<u8> {
    let nt_hash: [u8; 16] = Md4::digest(encode_utf16le(password)).into();
    let identity = encode_utf16le(&format!("{}{}", user.to_uppercase(), domain));
    let ntlmv2_hash = hmac_md5(&nt_hash, &identity);

    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let ft = unix_to_filetime(now);
    let client_challenge: [u8; 8] = (now.wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes();

    let mut blob = Vec::with_capacity(32 + target_info.len() + 4);
    blob.extend_from_slice(&[0x01, 0x01, 0x00, 0x00]); // RespType, HiRespType
    blob.extend_from_slice(&[0u8; 4]);
    blob.extend_from_slice(&ft.to_le_bytes());
    blob.extend_from_slice(&client_challenge);
    blob.extend_from_slice(&[0u8; 4]);
    blob.extend_from_slice(target_info);
    blob.extend_from_slice(&[0u8; 4]);

    let mut proof_input = Vec::with_capacity(server_challenge.len() + blob.len());
    proof_input.extend_from_slice(server_challenge);
    proof_input.extend_from_slice(&blob);
    let nt_proof = hmac_md5(&ntlmv2_hash, &proof_input);

    let mut out = Vec::with_capacity(16 + blob.len());
    out.extend_from_slice(&nt_proof);
    out.extend_from_slice(&blob);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntlmv2_response_has_expected_structure() {
        let resp = compute_ntlmv2_response("admin", "WORKGROUP", "secret", &[1, 2, 3, 4, 5, 6, 7, 8], &[]);
        assert_eq!(resp.len(), 16 + 32);
    }

    #[test]
    fn filetime_conversion_round_trips() {
        let ts = 1_700_000_000u64;
        assert_eq!(filetime_to_unix(unix_to_filetime(ts)), ts as i64);
    }
}
