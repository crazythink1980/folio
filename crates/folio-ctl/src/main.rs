//! folio: Folio 管理 CLI（P4）。
//!
//! 只通过 **Admin HTTP(S) API** 操作，**不直连 folio.db / locks.sqlite**（本 crate 无
//! rusqlite / sqlx 依赖）。Admin 地址与 token 来自 `--url/--token` 或环境变量
//! `FOLIO_ADMIN_URL` / `FOLIO_ADMIN_TOKEN`。`--json` 输出原始 JSON 便于脚本。
//!
//! TLS：`--url https://...` 时用 rustls 连接；`--ca-cert <pem>` 指定信任的 CA
//! （缺省用系统 CA 存储），`--insecure` 跳过证书校验（仅测试用）。

use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme,
    StreamOwned,
};
use serde_json::Value;

#[derive(Parser)]
#[command(
    name = "folio",
    version,
    about = "Folio 管理 CLI（通过 Admin HTTP API）"
)]
struct Cli {
    /// Admin 基础地址（默认 env FOLIO_ADMIN_URL 或 http://127.0.0.1:8081）
    #[arg(long = "url", global = true)]
    admin_url: Option<String>,
    /// Admin token（默认 env FOLIO_ADMIN_TOKEN）
    #[arg(long = "token", global = true)]
    admin_token: Option<String>,
    /// https 时信任的 CA 证书（PEM；缺省用系统 CA 存储；env FOLIO_ADMIN_CA_CERT）
    #[arg(long = "ca-cert", global = true)]
    ca_cert: Option<String>,
    /// https 跳过证书校验（仅测试用；env FOLIO_ADMIN_INSECURE=1）
    #[arg(long, global = true)]
    insecure: bool,
    /// 输出原始 JSON（便于脚本）
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 用户相关
    User {
        #[command(subcommand)]
        cmd: UserCmd,
    },
    /// 存储相关
    Storage {
        #[command(subcommand)]
        cmd: StorageCmd,
    },
    /// 锁相关
    Lock {
        #[command(subcommand)]
        cmd: LockCmd,
    },
    /// 审计相关
    Audit {
        #[command(subcommand)]
        cmd: AuditCmd,
    },
}

#[derive(Subcommand)]
enum UserCmd {
    /// 列出用户（users_cache）
    List,
    /// 查询某用户配额
    Quota { user: String },
}

#[derive(Subcommand)]
enum StorageCmd {
    /// 块数 / 总大小 / 文件数 / 版本数
    Status,
}

#[derive(Subcommand)]
enum LockCmd {
    /// 列出当前锁
    List,
    /// 强制释放指定 token 的锁
    Release { token: String },
}

#[derive(Subcommand)]
enum AuditCmd {
    /// 最近审计记录
    Tail {
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },
    /// 按关键词搜索审计
    Search { query: String },
}

struct Resp {
    status: u16,
    body: String,
}

/// 传输层抽象：明文 TcpStream 或 rustls TLS 流。
trait ReadWrite: Read + Write {}
impl ReadWrite for TcpStream {}
impl ReadWrite for StreamOwned<ClientConnection, TcpStream> {}

/// `--insecure`：接受任意服务器证书（仅测试用）。
#[derive(Debug)]
struct NoVerifier;

impl ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    #[allow(deprecated)]
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// 加载系统 CA 存储（常见路径；取第一个存在的）。
fn load_system_roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    let candidates = [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
        "/etc/ssl/cert.pem",
    ];
    for path in candidates {
        if let Ok(f) = File::open(path) {
            let mut rd = BufReader::new(f);
            for c in rustls_pemfile::certs(&mut rd).flatten() {
                let _ = roots.add(c);
            }
            if !roots.is_empty() {
                break;
            }
        }
    }
    roots
}

/// 构建 TLS 配置（仅 https 需要）。
fn build_tls(ca_cert: Option<&str>, insecure: bool) -> Result<Arc<ClientConfig>> {
    if insecure {
        let cfg = ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerifier))
            .with_no_client_auth();
        return Ok(Arc::new(cfg));
    }
    let mut roots = RootCertStore::empty();
    match ca_cert {
        Some(path) => {
            let mut rd =
                BufReader::new(File::open(path).with_context(|| format!("open ca_cert {path}"))?);
            for c in rustls_pemfile::certs(&mut rd) {
                roots.add(c?).context("add ca cert")?;
            }
        }
        None => {
            roots = load_system_roots();
        }
    }
    if roots.is_empty() {
        bail!("https 需要信任的 CA：请用 --ca-cert <pem> 指定，或 --insecure（仅测试）");
    }
    let cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// 极简 HTTP/1.1(S) 客户端（Connection: close 读到 EOF）。`tls=Some` 时走 https。
fn http_call(
    base: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    tls: Option<&Arc<ClientConfig>>,
) -> Result<Resp> {
    let (rest, https) = if let Some(r) = base.strip_prefix("https://") {
        (r, true)
    } else if let Some(r) = base.strip_prefix("http://") {
        (r, false)
    } else {
        (base, false)
    };
    let (hostport, _) = rest.split_once('/').unwrap_or((rest, ""));
    let default_port = if https { 443 } else { 80 };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().context("invalid port")?),
        None => (hostport.to_string(), default_port),
    };
    let tcp = TcpStream::connect((host.as_str(), port))
        .with_context(|| format!("connect {host}:{port}"))?;
    let mut stream: Box<dyn ReadWrite> = if https {
        let cfg = tls.ok_or_else(|| anyhow::anyhow!("https 需要 TLS 配置"))?;
        let sn = ServerName::try_from(host.clone())
            .map_err(|_| anyhow::anyhow!("invalid server name: {host}"))?;
        let conn = ClientConnection::new(cfg.clone(), sn)?;
        Box::new(StreamOwned::new(conn, tcp))
    } else {
        Box::new(tcp)
    };
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\n{auth}Connection: close\r\nContent-Length: 0\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).context("send request")?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).context("read response")?;
    let text = String::from_utf8_lossy(&buf).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .context("parse status line")?;
    Ok(Resp {
        status,
        body: body.to_string(),
    })
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn print_json(v: &Value, raw: &str, json: bool) -> Result<()> {
    if json {
        println!("{raw}");
    } else {
        println!("{}", serde_json::to_string_pretty(v)?);
    }
    Ok(())
}

fn main() -> Result<()> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let _ = tracing_subscriber::fmt().with_target(false).try_init();
    let cli = Cli::parse();
    let base = cli
        .admin_url
        .or_else(|| std::env::var("FOLIO_ADMIN_URL").ok())
        .unwrap_or_else(|| "http://127.0.0.1:8081".to_string());
    let ca_cert = cli
        .ca_cert
        .clone()
        .or_else(|| std::env::var("FOLIO_ADMIN_CA_CERT").ok());
    let insecure = cli.insecure
        || matches!(
            std::env::var("FOLIO_ADMIN_INSECURE").ok().as_deref(),
            Some("1") | Some("true") | Some("yes")
        );
    let tls = if base.starts_with("https://") {
        Some(build_tls(ca_cert.as_deref(), insecure)?)
    } else {
        None
    };
    let admin_token = cli
        .admin_token
        .or_else(|| std::env::var("FOLIO_ADMIN_TOKEN").ok());

    let (method, path) = match &cli.command {
        Command::User { cmd } => match cmd {
            UserCmd::List => ("GET", "/admin/users".to_string()),
            // 配额通过 users 列表客户端筛选（无需额外端点）。
            UserCmd::Quota { .. } => ("GET", "/admin/users".to_string()),
        },
        Command::Storage { cmd } => match cmd {
            StorageCmd::Status => ("GET", "/admin/storage".to_string()),
        },
        Command::Lock { cmd } => match cmd {
            LockCmd::List => ("GET", "/admin/locks".to_string()),
            LockCmd::Release { token: lock_token } => {
                ("POST", format!("/admin/locks/{lock_token}/release"))
            }
        },
        Command::Audit { cmd } => match cmd {
            AuditCmd::Tail { limit } => ("GET", format!("/admin/audit?limit={limit}")),
            AuditCmd::Search { query } => ("GET", format!("/admin/audit?q={}", urlencode(query))),
        },
    };

    let resp = http_call(&base, method, &path, admin_token.as_deref(), tls.as_ref())?;
    if resp.status >= 400 {
        let msg = serde_json::from_str::<Value>(&resp.body)
            .ok()
            .and_then(|v| v.get("error").cloned())
            .map(|v| v.to_string())
            .unwrap_or_else(|| resp.body.clone());
        bail!("admin API error {}: {}", resp.status, msg.trim());
    }

    // user quota 需要客户端筛选。
    if let Command::User {
        cmd: UserCmd::Quota { user },
    } = &cli.command
    {
        let v: Value = serde_json::from_str(&resp.body).context("parse users json")?;
        let found = v
            .get("users")
            .and_then(|u| u.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|e| e.get("username").and_then(|x| x.as_str()) == Some(user.as_str()))
            })
            .cloned();
        return match found {
            Some(entry) => print_json(&entry, &entry.to_string(), cli.json),
            None => {
                bail!("user not found: {user}")
            }
        };
    }

    let v: Value = serde_json::from_str(&resp.body).context("parse response json")?;
    print_json(&v, &resp.body, cli.json)
}
