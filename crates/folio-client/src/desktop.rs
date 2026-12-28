//! 桌面能力：首次配置向导（axum 本地 HTTP，127.0.0.1 随机端口，自动开浏览器）。
//!
//! 安全：token 写入主配置（`chmod 600`）；**口令不写主配置**，写入同目录 `.foliosyncd.secret`
//! （`chmod 600`）并提示（生产可换 OS keyring）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use axum::extract::State;
use axum::response::Html;
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Deserialize;

use folio_client::Config;

#[derive(Clone)]
struct WizardState {
    cfg_path: PathBuf,
    result: Arc<Mutex<Option<Config>>>,
    tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
}

#[derive(Deserialize)]
struct FormData {
    server_url: String,
    auth_kind: String,
    token: Option<String>,
    username: Option<String>,
    password: Option<String>,
    local_dir: String,
}

/// 运行配置向导，阻塞直到用户提交，返回新配置。
pub fn run(cfg_path: &Path) -> Result<Config> {
    let rt = tokio::runtime::Runtime::new().context("tokio runtime")?;
    rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let state = WizardState {
            cfg_path: cfg_path.to_path_buf(),
            result: Arc::new(Mutex::new(None)),
            tx: Arc::new(Mutex::new(Some(tx))),
        };
        let app = Router::new()
            .route("/", get(show_form))
            .route("/submit", post(submit))
            .with_state(state.clone());
        let url = format!("http://{addr}/");
        println!("首次配置向导已启动：{url}  （已尝试在浏览器打开；完成三字段后关闭页面即可）");
        let _ = open::that(&url);
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await?;
        let cfg = state
            .result
            .lock()
            .map_err(|_| anyhow::anyhow!("wizard lock poisoned"))?
            .take()
            .context("wizard closed without a submitted config")?;
        Ok(cfg)
    })
}

async fn show_form() -> Html<&'static str> {
    Html(FORM_HTML)
}

async fn submit(State(st): State<WizardState>, Form(f): Form<FormData>) -> Html<String> {
    match build_and_save(&st, &f) {
        Ok(()) => {
            if let Ok(mut guard) = st.tx.lock() {
                if let Some(tx) = guard.take() {
                    let _ = tx.send(());
                }
            }
            Html("<h3>配置完成，可关闭此页面。</h3>".to_string())
        }
        Err(e) => Html(format!("<h3>提交失败：{e}</h3>")),
    }
}

fn build_and_save(st: &WizardState, f: &FormData) -> Result<()> {
    let mut cfg = Config {
        server_url: f.server_url.trim().to_string(),
        local_dir: PathBuf::from(f.local_dir.trim()),
        ..Config::default()
    };
    match f.auth_kind.as_str() {
        "password" => {
            cfg.username = f.username.clone().map(|s| s.trim().to_string());
            if let Some(pw) = &f.password {
                let secret = st.cfg_path.with_file_name(".foliosyncd.secret");
                std::fs::write(&secret, pw)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600));
                }
                eprintln!(
                    "WARN: 口令已写入 {}（权限 0600，未写入主配置；生产可改 OS keyring）",
                    secret.display()
                );
            }
        }
        _ => {
            cfg.token = f.token.clone().map(|s| s.trim().to_string());
        }
    }
    // 主配置保存（chmod 600）。
    if let Some(parent) = st.cfg_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    Config::save(&st.cfg_path, &cfg)?;
    *st.result
        .lock()
        .map_err(|_| anyhow::anyhow!("wizard lock poisoned"))? = Some(cfg.clone());
    Ok(())
}

const FORM_HTML: &str = r#"<!doctype html><html><head><meta charset="utf-8"><title>Folio 同步配置</title>
<style>body{font-family:sans-serif;max-width:520px;margin:40px auto;padding:0 16px}
label{display:block;margin:12px 0 4px;font-weight:600}input,select{width:100%;padding:8px;box-sizing:border-box}
button{margin-top:20px;padding:10px 18px;font-size:16px}</style></head><body>
<h2>Folio 同步 · 首次配置</h2>
<form method="post" action="/submit">
  <label>服务器地址</label>
  <input name="server_url" placeholder="http://192.168.8.111:8082" required>
  <label>认证方式</label>
  <select name="auth_kind"><option value="token">Token（Bearer）</option><option value="password">账号密码（Basic/LDAP）</option></select>
  <label>Token（选 Token 时填）</label>
  <input name="token" placeholder="Bearer token">
  <label>用户名（选账号密码时填）</label>
  <input name="username" placeholder="username">
  <label>密码（选账号密码时填；不写入主配置）</label>
  <input name="password" type="password" placeholder="password">
  <label>本地同步文件夹</label>
  <input name="local_dir" placeholder="/home/user/folio" required>
  <button type="submit">保存并开始同步</button>
</form></body></html>"#;
