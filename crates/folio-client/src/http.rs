//! 极简同步 HTTP 客户端（仅 `http://`；TLS 见 P7）。支持 Bearer / Basic 认证。

use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::dto::{
    ChunkRefDto, CommitRequest, ListEntry, ListResponse, Manifest, MissingRequest, MissingResponse,
};

/// commit 结果。
pub enum CommitOutcome {
    /// 提交成功，新版本号。
    Known(i64),
    /// 版本冲突（携带当前 master 版本号）。
    Conflict(i64),
}

/// 同步 API 客户端。
pub struct SyncClient {
    host: String,
    port: u16,
    auth: Option<String>,
    tls: Option<Arc<ClientConfig>>,
}

/// 传输层抽象：明文 TcpStream 或 rustls TLS 流。
trait ReadWrite: Read + Write {}
impl ReadWrite for TcpStream {}
impl ReadWrite for StreamOwned<ClientConnection, TcpStream> {}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

impl SyncClient {
    /// 构造。`server_url` 支持 `http://` 或 `https://`；https 时须给 `ca_cert`（自签时指向服务器 cert.pem）。
    pub fn new(
        server_url: &str,
        token: Option<&str>,
        user: Option<&str>,
        pass: Option<&str>,
        ca_cert: Option<&str>,
    ) -> Result<Self> {
        let (base, https) = if let Some(r) = server_url.strip_prefix("https://") {
            (r, true)
        } else if let Some(r) = server_url.strip_prefix("http://") {
            (r, false)
        } else {
            bail!("server_url 需以 http:// 或 https:// 开头: {server_url}");
        };
        let (hostport, _) = base.split_once('/').unwrap_or((base, ""));
        let default_port = if https { 443 } else { 80 };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().context("port")?),
            None => (hostport.to_string(), default_port),
        };
        let auth = if let Some(t) = token {
            Some(format!("Bearer {t}"))
        } else {
            match (user, pass) {
                (Some(u), Some(p)) => Some(format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"))
                )),
                _ => None,
            }
        };
        let tls = if https {
            let ca = ca_cert.ok_or_else(|| {
                anyhow::anyhow!("https 需要 ca_cert（自签时指向服务器 cert.pem）")
            })?;
            let mut roots = RootCertStore::empty();
            let mut rd =
                BufReader::new(File::open(ca).with_context(|| format!("open ca_cert {ca}"))?);
            for c in rustls_pemfile::certs(&mut rd) {
                roots.add(c?).context("add root cert")?;
            }
            let cfg = ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            Some(Arc::new(cfg))
        } else {
            None
        };
        Ok(Self {
            host,
            port,
            auth,
            tls,
        })
    }

    /// 建立连接（按需 TLS）。
    fn connect(&self) -> Result<Box<dyn ReadWrite>> {
        let tcp = TcpStream::connect((self.host.as_str(), self.port))
            .with_context(|| format!("connect {}:{}", self.host, self.port))?;
        if let Some(cfg) = &self.tls {
            let sn = ServerName::try_from(self.host.clone())
                .map_err(|_| anyhow::anyhow!("invalid server name: {}", self.host))?;
            let conn = ClientConnection::new(cfg.clone(), sn)?;
            Ok(Box::new(StreamOwned::new(conn, tcp)))
        } else {
            Ok(Box::new(tcp))
        }
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        ctype: Option<&str>,
    ) -> Result<(u16, Vec<u8>)> {
        let mut s = self.connect()?;
        let auth = self
            .auth
            .as_ref()
            .map(|a| format!("Authorization: {a}\r\n"))
            .unwrap_or_default();
        let ct = ctype
            .map(|c| format!("Content-Type: {c}\r\n"))
            .unwrap_or_default();
        let len = body.map(|b| b.len()).unwrap_or(0);
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}:{}\r\n{auth}{ct}Connection: close\r\nContent-Length: {len}\r\n\r\n",
            self.host, self.port
        );
        let mut buf = head.into_bytes();
        if let Some(b) = body {
            buf.extend_from_slice(b);
        }
        s.write_all(&buf).context("send request")?;
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).context("read response")?;
        let pos = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| anyhow::anyhow!("malformed response"))?;
        let head = String::from_utf8_lossy(&resp[..pos]).to_string();
        let body = resp[pos + 4..].to_vec();
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| anyhow::anyhow!("bad status line"))?;
        Ok((status, body))
    }

    /// 拉 manifest。
    pub fn manifest(&self, path: &str, version: Option<i64>) -> Result<Manifest> {
        let mut q = format!("/manifest?path={}", urlencode(path));
        if let Some(v) = version {
            q.push_str(&format!("&version={v}"));
        }
        let (st, b) = self.request("GET", &q, None, None)?;
        if st != 200 {
            bail!("manifest {}: {}", st, String::from_utf8_lossy(&b));
        }
        Ok(serde_json::from_slice(&b)?)
    }

    /// 提交新版本（乐观并发）。
    pub fn commit(&self, path: &str, parent: i64, chunks: &[ChunkRefDto]) -> Result<CommitOutcome> {
        let req = CommitRequest {
            parent_version: parent,
            chunk_list: chunks.to_vec(),
        };
        let body = serde_json::to_vec(&req)?;
        let q = format!("/commit?path={}", urlencode(path));
        let (st, b) = self.request("POST", &q, Some(&body), Some("application/json"))?;
        match st {
            200 => {
                let v: serde_json::Value = serde_json::from_slice(&b)?;
                Ok(CommitOutcome::Known(v["version_id"].as_i64().unwrap_or(0)))
            }
            409 => {
                let v: serde_json::Value = serde_json::from_slice(&b).unwrap_or_default();
                Ok(CommitOutcome::Conflict(
                    v["current_version"].as_i64().unwrap_or(0),
                ))
            }
            _ => bail!("commit {}: {}", st, String::from_utf8_lossy(&b)),
        }
    }

    /// 查询缺失块。
    pub fn missing(&self, hashes: &[String]) -> Result<Vec<String>> {
        let body = serde_json::to_vec(&MissingRequest {
            hashes: hashes.to_vec(),
        })?;
        let (st, b) = self.request(
            "POST",
            "/blocks/missing",
            Some(&body),
            Some("application/json"),
        )?;
        if st != 200 {
            bail!("blocks/missing {}: {}", st, String::from_utf8_lossy(&b));
        }
        let r: MissingResponse = serde_json::from_slice(&b)?;
        Ok(r.missing)
    }

    /// 上传块（服务端幂等）。
    pub fn put_block(&self, hash: &str, bytes: &[u8]) -> Result<()> {
        let (st, b) = self.request(
            "PUT",
            &format!("/blocks/{hash}"),
            Some(bytes),
            Some("application/octet-stream"),
        )?;
        if st != 200 && st != 201 {
            bail!("put_block {}: {}", st, String::from_utf8_lossy(&b));
        }
        Ok(())
    }

    /// 下载块。
    pub fn get_block(&self, hash: &str) -> Result<Vec<u8>> {
        let (st, b) = self.request("GET", &format!("/blocks/{hash}"), None, None)?;
        if st != 200 {
            bail!("get_block {}: {}", st, String::from_utf8_lossy(&b));
        }
        Ok(b)
    }
    /// 目录列举（pull 远端发现）。
    pub fn list(&self, path: &str, depth: u32) -> Result<Vec<ListEntry>> {
        let q = format!("/list?path={}&depth={depth}", urlencode(path));
        let (st, b) = self.request("GET", &q, None, None)?;
        if st != 200 {
            bail!("list {}: {}", st, String::from_utf8_lossy(&b));
        }
        let r: ListResponse = serde_json::from_slice(&b)?;
        Ok(r.entries)
    }
}
