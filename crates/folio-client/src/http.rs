//! 极简同步 HTTP 客户端（仅 `http://`；TLS 见 P7）。支持 Bearer / Basic 认证。

use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::dto::{
    ChunkRefDto, CommitRequest, ListEntry, ListResponse, Manifest, MissingRequest, MissingResponse,
    TreeCommitRequest, TreeCommitResponse, TreeOpDto, TreeOpResultDto,
};

/// 树级 commit 结果。
pub enum TreeCommitOutcome {
    /// 成功：新树版本 + 各操作结果。
    Known {
        /// 新树版本。
        tree_version: i64,
        /// 各操作结果。
        results: Vec<TreeOpResultDto>,
    },
    /// 冲突（树版本或文件版本不匹配；整批未生效）。
    Conflict {
        /// 当前树版本。
        current_tree_version: i64,
    },
}

/// commit 结果。
pub enum CommitOutcome {
    /// 提交成功，新版本号。
    Known(i64),
    /// 版本冲突（携带当前 master 版本号）。
    Conflict(i64),
}

/// 同步 API 客户端。
///
/// 认证方式：
/// - `token` 配置 → 直接用预共享 Bearer token；
/// - `username`+口令 → 启动时调用 `POST /auth/login` 换取**会话 token**（`Bearer`），
///   之后所有请求带它；遇到 401（服务重启/过期）自动重新登录一次再重试。
pub struct SyncClient {
    host: String,
    port: u16,
    auth: Mutex<Option<String>>,
    creds: Option<(String, String)>,
    tls: Option<Arc<ClientConfig>>,
    /// 服务器登录响应给出的根路径（隔离模式为 `/用户名`）；未登录时为 None（按 `/` 用）。
    remote_root: Mutex<Option<String>>,
    /// 持久连接（keep-alive）；用 Mutex 串行化访问，连接失效时自动重连。
    conn: Mutex<Option<Box<dyn ReadWrite>>>,
}

fn basic_header(user: &str, pass: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
    )
}

/// 从流中读一行（以 \r\n 或 \n 结束，去掉换行符）。
fn read_line(s: &mut dyn ReadWrite, out: &mut Vec<u8>) -> Result<()> {
    let mut byte = [0u8; 1];
    loop {
        s.read_exact(&mut byte).context("read byte")?;
        if byte[0] == b'\n' {
            if out.last() == Some(&b'\r') {
                out.pop();
            }
            return Ok(());
        }
        out.push(byte[0]);
        if out.len() > 64 * 1024 {
            bail!("response header line too long");
        }
    }
}

/// 传输层抽象：明文 TcpStream 或 rustls TLS 流。
trait ReadWrite: Read + Write + Send {}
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
        let mut creds: Option<(String, String)> = None;
        let auth: Option<String> = if let Some(t) = token {
            Some(format!("Bearer {t}"))
        } else {
            match (user, pass) {
                (Some(u), Some(p)) => {
                    creds = Some((u.to_string(), p.to_string()));
                    // 先以 Basic 作为回退（服务端不支持 /auth/login 时仍可用）。
                    Some(basic_header(u, p))
                }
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
        let client = Self {
            host,
            port,
            auth: Mutex::new(auth),
            creds,
            tls,
            remote_root: Mutex::new(None),
            conn: Mutex::new(None),
        };
        // 有账号密码时，尝试登录换会话 token（失败则保留 Basic 回退）。
        if client.creds.is_some() {
            match client.try_login() {
                Ok(true) => {}
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "login request failed; falling back to Basic auth");
                }
            }
        }
        Ok(client)
    }

    /// 调 `POST /auth/login`（用账号密码）换会话 token；成功则把 `auth` 设为 `Bearer <token>`。
    /// 返回 `Ok(true)` 表示已拿到会话 token。
    pub fn try_login(&self) -> Result<bool> {
        let Some((u, p)) = &self.creds else {
            return Ok(false);
        };
        let basic = basic_header(u, p);
        let (st, body) = self.raw_request("POST", "/auth/login", None, None, Some(&basic))?;
        if st != 200 {
            return Ok(false);
        }
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        if let Some(tok) = v.get("token").and_then(|t| t.as_str()) {
            if let Ok(mut g) = self.auth.lock() {
                *g = Some(format!("Bearer {tok}"));
            }
            if let Some(root) = v.get("root").and_then(|r| r.as_str()) {
                if let Ok(mut g) = self.remote_root.lock() {
                    *g = Some(root.to_string());
                }
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// 远端根路径：登录响应给出的 `root`（隔离模式 `/用户名`），否则 `/`。
    pub fn remote_root(&self) -> String {
        self.remote_root
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "/".to_string())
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

    /// 发请求；若返回 401 且配置了账号密码 → 重新登录一次并重试。
    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        ctype: Option<&str>,
    ) -> Result<(u16, Vec<u8>)> {
        let auth = self.auth.lock().ok().and_then(|g| g.clone());
        let (st, resp) = self.raw_request(method, path, body, ctype, auth.as_deref())?;
        if st == 401 && self.creds.is_some() {
            // 会话失效（服务重启/过期）→ 重新登录一次再重试。
            if let Ok(true) = self.try_login() {
                let auth2 = self.auth.lock().ok().and_then(|g| g.clone());
                return self.raw_request(method, path, body, ctype, auth2.as_deref());
            }
        }
        Ok((st, resp))
    }

    fn raw_request(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        ctype: Option<&str>,
        auth_override: Option<&str>,
    ) -> Result<(u16, Vec<u8>)> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("connection lock poisoned"))?;
        if guard.is_none() {
            *guard = Some(self.connect()?);
        }
        // 一次请求失败（连接过期/被服务端关闭）→ 丢弃连接、重连重试一次。
        let res = self.exchange(
            guard.as_mut().unwrap().as_mut(),
            method,
            path,
            body,
            ctype,
            auth_override,
        );
        match res {
            Ok(v) => Ok(v),
            Err(_) => {
                *guard = Some(self.connect()?);
                self.exchange(
                    guard.as_mut().unwrap().as_mut(),
                    method,
                    path,
                    body,
                    ctype,
                    auth_override,
                )
            }
        }
    }

    /// 在给定连接上发一个 keep-alive 请求并按 Content-Length 精确读响应体。
    fn exchange(
        &self,
        s: &mut dyn ReadWrite,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        ctype: Option<&str>,
        auth_override: Option<&str>,
    ) -> Result<(u16, Vec<u8>)> {
        let auth = auth_override
            .map(|a| format!("Authorization: {a}\r\n"))
            .unwrap_or_default();
        let ct = ctype
            .map(|c| format!("Content-Type: {c}\r\n"))
            .unwrap_or_default();
        let len = body.map(|b| b.len()).unwrap_or(0);
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}:{}\r\n{auth}{ct}Connection: keep-alive\r\nContent-Length: {len}\r\n\r\n",
            self.host, self.port
        );
        let mut buf = head.into_bytes();
        if let Some(b) = body {
            buf.extend_from_slice(b);
        }
        s.write_all(&buf).context("send request")?;
        // 逐行读状态行与响应头，直到空行。
        let mut line = Vec::new();
        let mut status: Option<u16> = None;
        let mut content_len: usize = 0;
        loop {
            line.clear();
            read_line(s, &mut line).context("read response header")?;
            if line.is_empty() {
                break;
            }
            let text = String::from_utf8_lossy(&line);
            if status.is_none() {
                status = text.split_whitespace().nth(1).and_then(|x| x.parse().ok());
            } else if let Some((k, v)) = text.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let status = status.ok_or_else(|| anyhow::anyhow!("bad status line"))?;
        let mut resp_body = vec![0u8; content_len];
        if content_len > 0 {
            s.read_exact(&mut resp_body).context("read response body")?;
        }
        Ok((status, resp_body))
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
            delete: false,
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

    /// 当前树版本。
    pub fn tree_version(&self) -> Result<i64> {
        let (st, b) = self.request("GET", "/tree", None, None)?;
        if st != 200 {
            bail!("tree {}: {}", st, String::from_utf8_lossy(&b));
        }
        let v: serde_json::Value = serde_json::from_slice(&b)?;
        Ok(v["tree_version"].as_i64().unwrap_or(0))
    }

    /// 树级原子提交（put/delete/rename 单事务）。冲突返回 `Conflict`（整批未生效）。
    pub fn commit_tree(
        &self,
        parent_tree_version: i64,
        ops: Vec<TreeOpDto>,
    ) -> Result<TreeCommitOutcome> {
        let req = TreeCommitRequest {
            parent_tree_version,
            ops,
        };
        let body = serde_json::to_vec(&req)?;
        let (st, b) = self.request(
            "POST",
            "/commit/tree",
            Some(&body),
            Some("application/json"),
        )?;
        match st {
            200 => {
                let r: TreeCommitResponse = serde_json::from_slice(&b)?;
                Ok(TreeCommitOutcome::Known {
                    tree_version: r.tree_version,
                    results: r.results,
                })
            }
            409 => {
                let v: serde_json::Value = serde_json::from_slice(&b).unwrap_or_default();
                Ok(TreeCommitOutcome::Conflict {
                    current_tree_version: v["current_tree_version"].as_i64().unwrap_or(0),
                })
            }
            _ => bail!("commit_tree {}: {}", st, String::from_utf8_lossy(&b)),
        }
    }

    /// 提交删除墓碑（parent 必须与远端当前 master 一致）。
    pub fn delete(&self, path: &str, parent: i64) -> Result<CommitOutcome> {
        let req = CommitRequest {
            parent_version: parent,
            chunk_list: Vec::new(),
            delete: true,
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
            _ => bail!("delete {}: {}", st, String::from_utf8_lossy(&b)),
        }
    }

    /// 恢复回收站中被删除的文件。
    pub fn restore(&self, path: &str) -> Result<i64> {
        let q = format!("/restore?path={}", urlencode(path));
        let (st, b) = self.request("POST", &q, Some(&[]), None)?;
        if st != 200 {
            bail!("restore {}: {}", st, String::from_utf8_lossy(&b));
        }
        let v: serde_json::Value = serde_json::from_slice(&b)?;
        Ok(v["version_id"].as_i64().unwrap_or(0))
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
