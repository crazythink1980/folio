//! `foliosyncd`: Folio 同步客户端。
//!
//! 默认运行 daemon：读取配置 → `notify` 监听本地目录（去抖 2s 触发 push）→ 周期全量扫描/pull。
//! 子命令：`sync-once` / `install`（开机自启）/ `uninstall`。
//!
//! 桌面能力（托盘 / 配置向导 / 系统通知）在 `--features desktop` 下启用；本仓 CI 为无 GUI 环境，
//! 默认 features 为空（纯 daemon）。系统通知见 `notify()`。

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use notify::{RecursiveMode, Watcher};

use folio_client::dto::TreeOpDto;
use folio_client::engine::{self, PushOutcome};
use folio_client::http::{CommitOutcome, TreeCommitOutcome};
use folio_client::{Config, StateStore, SyncClient};

#[cfg(feature = "desktop")]
mod desktop;
#[cfg(feature = "tray")]
mod tray;

#[derive(Parser)]
#[command(name = "foliosyncd", version, about = "Folio 同步客户端（daemon）")]
struct Cli {
    /// 配置文件路径（默认 env FOLIOSYNCD_CONFIG 或 ~/.config/foliosyncd/foliosyncd.toml）
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// 上传限速（字节/秒，0=不限；覆盖配置文件）
    #[arg(long, global = true)]
    upload_limit: Option<u64>,
    /// 下载限速（字节/秒，0=不限；覆盖配置文件）
    #[arg(long, global = true)]
    download_limit: Option<u64>,
    /// 块上传并发（覆盖配置文件）
    #[arg(long, global = true)]
    upload_concurrency: Option<usize>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// 执行一次 push + pull 后退出。
    SyncOnce,
    /// 运行首次配置向导（需 --features desktop）。
    Wizard,
    /// 打开/修改配置向导（设置界面；需 --features desktop）。
    Config,
    /// 安装开机自启（Linux：systemd user unit）。
    Install,
    /// 移除开机自启。
    Uninstall,
}

/// 用户级配置路径：`~/.config/foliosyncd/foliosyncd.toml`（或 $XDG_CONFIG_HOME）。
fn user_config_path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_else(|| folio_client::config::home_dir().join(".config"));
    base.join("foliosyncd").join("foliosyncd.toml")
}

fn config_path(cli: &Cli) -> PathBuf {
    cli.config
        .clone()
        .or_else(|| std::env::var("FOLIOSYNCD_CONFIG").ok().map(PathBuf::from))
        .unwrap_or_else(user_config_path)
}

struct Ctx {
    client: SyncClient,
    state: StateStore,
    cfg: Config,
}

fn setup(cli: &Cli) -> Result<Ctx> {
    let path = config_path(cli);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    #[cfg(feature = "desktop")]
    if !path.exists() {
        eprintln!("未找到配置，正在打开首次配置向导…");
        let _ = desktop::run(&path).context("config wizard")?;
    }
    #[cfg(not(feature = "desktop"))]
    if !path.exists() {
        anyhow::bail!(
            "未找到配置文件 {}。普通用户请使用桌面版（默认构建）双击运行，或运行 `foliosyncd config` 打开图形配置向导；服务器可用 --config 指定配置。",
            path.display()
        );
    }
    let mut cfg = Config::load(&path).with_context(|| format!("load config {}", path.display()))?;
    if let Some(v) = cli.upload_limit {
        cfg.upload_limit_bps = v;
    }
    if let Some(v) = cli.download_limit {
        cfg.download_limit_bps = v;
    }
    if let Some(v) = cli.upload_concurrency {
        cfg.upload_concurrency = v.max(1);
    }
    std::fs::create_dir_all(&cfg.local_dir).ok();
    let pass = cfg.password().or_else(|| read_secret(&path));
    let client = SyncClient::new(
        &cfg.server_url,
        cfg.token.as_deref(),
        cfg.username.as_deref(),
        pass.as_deref(),
        cfg.ca_cert.as_deref(),
    )?;
    let state_path = {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        parent.join(".foliosyncd-state.sqlite")
    };
    let state = StateStore::open(&state_path)?;
    Ok(Ctx { client, state, cfg })
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .unwrap_or_else(|| "client".to_string())
}

/// 从配置同目录的 `.foliosyncd.secret` 读取口令（向导写入；口令不进主配置）。
fn read_secret(cfg_path: &std::path::Path) -> Option<String> {
    let secret = cfg_path.with_file_name(".foliosyncd.secret");
    std::fs::read_to_string(secret)
        .ok()
        .map(|s| s.trim_end_matches(['\n', '\r']).to_string())
        .filter(|s| !s.is_empty())
}

fn remote_to_local(root_dir: &Path, remote_root: &str, remote: &str) -> PathBuf {
    let base = remote_root.trim_end_matches('/');
    let rel = if base.is_empty() {
        remote.trim_start_matches('/')
    } else {
        remote
            .strip_prefix(base)
            .unwrap_or(remote)
            .trim_start_matches('/')
    };
    root_dir.join(rel)
}

fn local_to_remote(remote_root: &str, local_dir: &Path, file: &Path) -> String {
    let rel = file
        .strip_prefix(local_dir)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/");
    let r = remote_root.trim_end_matches('/');
    if r.is_empty() {
        format!("/{rel}")
    } else {
        format!("{r}/{rel}")
    }
}

fn run_cycle(ctx: &Ctx) -> Result<()> {
    let host = hostname();
    let root = ctx
        .cfg
        .remote_root
        .clone()
        .unwrap_or_else(|| ctx.client.remote_root());

    // 0) 检测本地删除：sync_state 有记录且本地文件不存在 → 记入本地删除墓碑，等待推送。
    for (remote, st) in ctx.state.all()? {
        let local = remote_to_local(&ctx.cfg.local_dir, &root, &remote);
        if !local.exists() && !ctx.state.has_local_delete(&remote)? {
            ctx.state.mark_local_delete(&remote, st.version_id)?;
            tracing::info!(%remote, "local deletion detected");
        }
    }

    // 1) pull：用 /list 发现远端新建 / 更新 / 删除
    let summary = engine::pull_tree(&ctx.client, &ctx.state, &ctx.cfg.local_dir, &root, &ctx.cfg)?;
    if summary.downloaded > 0 {
        tracing::info!(downloaded = summary.downloaded, "pulled remote changes");
        notify(
            "Folio 已同步",
            &format!("下载 {} 个远端更新", summary.downloaded),
            &ctx.cfg.local_dir,
        );
    }
    if summary.deleted_backup > 0 {
        tracing::warn!(
            deleted_backup = summary.deleted_backup,
            "remote deletions moved to backup"
        );
        notify(
            "Folio 远端删除",
            &format!(
                "{} 个文件已移到 ~/.foliosyncd/deleted（未静默删除）",
                summary.deleted_backup
            ),
            &ctx.cfg.local_dir,
        );
    }
    // 1.5) push 本地删除 + 重命名：先做重命名配对（内容哈希相同），再以树级原子提交
    //      批量下发 rename/delete（冲突时回退为逐文件删除）。
    let pending = ctx.state.pending_deletes()?;
    if !pending.is_empty() {
        // 候选新文件：本地存在、sync_state 无记录、非待删
        let mut new_files: Vec<(String, String)> = Vec::new();
        for file in engine::scan_local(&ctx.cfg.local_dir, &ctx.cfg.exclude)? {
            let remote = local_to_remote(&root, &ctx.cfg.local_dir, &file);
            if ctx.state.get(&remote)?.is_none() && !ctx.state.has_local_delete(&remote)? {
                if let Ok(h) = folio_client::chunk::file_blake3(&file) {
                    new_files.push((remote, h));
                }
            }
        }
        let mut renames: Vec<(String, String, i64, String)> = Vec::new();
        let mut deletes: Vec<(String, i64)> = Vec::new();
        let mut used = vec![false; new_files.len()];
        for (remote, parent) in &pending {
            let mut paired = false;
            if let Some(st) = ctx.state.get(remote)? {
                for (i, (nremote, nhash)) in new_files.iter().enumerate() {
                    if !used[i] && *nhash == st.content_hash {
                        used[i] = true;
                        renames.push((
                            remote.clone(),
                            nremote.clone(),
                            *parent,
                            st.content_hash.clone(),
                        ));
                        paired = true;
                        break;
                    }
                }
            }
            if !paired {
                deletes.push((remote.clone(), *parent));
            }
        }
        let mut ops: Vec<TreeOpDto> = Vec::new();
        for (from, to, version, _) in &renames {
            ops.push(TreeOpDto::Rename {
                from: from.clone(),
                to: to.clone(),
                parent_version: Some(*version),
            });
        }
        for (remote, parent) in &deletes {
            ops.push(TreeOpDto::Delete {
                path: remote.clone(),
                parent_version: Some(*parent),
            });
        }
        if !ops.is_empty() {
            let tv = ctx.client.tree_version()?;
            match ctx.client.commit_tree(tv, ops)? {
                TreeCommitOutcome::Known { .. } => {
                    for (from, to, version, hash) in renames {
                        ctx.state.remove(&from)?;
                        ctx.state.clear_local_delete(&from)?;
                        ctx.state.set(&to, version, &hash)?;
                        tracing::info!(%from, %to, "renamed remotely");
                    }
                    for (remote, _) in deletes {
                        ctx.state.clear_local_delete(&remote)?;
                        tracing::info!(%remote, "deleted remotely");
                    }
                }
                TreeCommitOutcome::Conflict {
                    current_tree_version,
                } => {
                    tracing::warn!(
                        current_tree_version,
                        "tree commit conflict; falling back to per-file deletes"
                    );
                    for (remote, parent) in ctx.state.pending_deletes()? {
                        match ctx.client.delete(&remote, parent)? {
                            CommitOutcome::Known(_) => {
                                ctx.state.clear_local_delete(&remote)?;
                                tracing::info!(%remote, "deleted remotely");
                            }
                            CommitOutcome::Conflict(_) => {
                                tracing::warn!(%remote, "delete conflict; retrying next cycle");
                            }
                        }
                    }
                }
            }
        }
    }

    // 2) push：本地新增/改动
    let results = engine::push_dir(
        &ctx.client,
        &ctx.state,
        &ctx.cfg.local_dir,
        &host,
        &ctx.cfg,
        &root,
    )?;
    for (remote, outcome) in results {
        match outcome {
            PushOutcome::Committed(v) => tracing::info!(%remote, version = v, "committed"),
            PushOutcome::ConflictCopy(copy) => {
                tracing::warn!(%remote, %copy, "conflict copy created");
                notify(
                    "Folio 冲突",
                    &format!("已生成冲突副本：{copy}"),
                    &ctx.cfg.local_dir,
                );
            }
            PushOutcome::UpToDate => {}
        }
    }
    Ok(())
}

fn run_daemon(cli: &Cli) -> Result<()> {
    let ctx = setup(cli)?;

    // 托盘（feature=tray）：与 daemon 共享 status/paused/stop。
    #[cfg(feature = "tray")]
    let tray_handles = tray::start(ctx.cfg.local_dir.clone(), config_path(cli));
    #[cfg(feature = "tray")]
    let (status, paused, stop) = (
        tray_handles.status.clone(),
        tray_handles.paused.clone(),
        tray_handles.stop.clone(),
    );
    #[cfg(not(feature = "tray"))]
    let (status, paused, stop) = (
        std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    use std::sync::atomic::Ordering;

    let (tx, rx) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if res.is_ok() {
            let _ = tx.send(());
        }
    })?;
    watcher.watch(&ctx.cfg.local_dir, RecursiveMode::Recursive)?;
    tracing::info!(
        dir = %ctx.cfg.local_dir.display(),
        interval_secs = ctx.cfg.interval_secs,
        upload_concurrency = ctx.cfg.upload_concurrency,
        "foliosyncd daemon started"
    );
    notify("Folio 同步", "foliosyncd 已启动", &ctx.cfg.local_dir);

    let do_sync = || {
        if stop.load(Ordering::Relaxed) || paused.load(Ordering::Relaxed) {
            return;
        }
        status.store(1, Ordering::Relaxed);
        let r = run_cycle(&ctx);
        status.store(if r.is_ok() { 0 } else { 2 }, Ordering::Relaxed);
        if let Err(e) = r {
            tracing::warn!(error = %e, "sync failed");
            notify("Folio 同步失败", &e.to_string(), &ctx.cfg.local_dir);
        }
    };
    do_sync(); // 启动兜底一次

    let debounce = Duration::from_secs(2);
    let interval = Duration::from_secs(ctx.cfg.interval_secs.max(5));
    loop {
        if stop.load(Ordering::Relaxed) {
            tracing::info!("quit requested");
            return Ok(());
        }
        match rx.recv_timeout(interval) {
            Ok(()) => {
                // 去抖：持续 drain 到 debounce 内无新事件
                loop {
                    match rx.recv_timeout(debounce) {
                        Ok(()) => {}
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                    }
                }
                do_sync();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => do_sync(),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

#[cfg(feature = "desktop")]
fn notify(summary: &str, body: &str, path: &std::path::Path) {
    let mut n = notify_rust::Notification::new();
    n.summary(summary).body(body);
    match n.show() {
        Ok(handle) => {
            // 冲突通知可点击打开所在目录（尽力而为）。
            let dir = path.parent().map(|p| p.to_path_buf());
            if let Some(dir) = dir {
                std::thread::spawn(move || {
                    handle.wait_for_action(|action| {
                        if action == "default" {
                            let _ = open::that(&dir);
                        }
                    });
                });
            }
        }
        Err(e) => tracing::warn!(error = %e, "notify failed"),
    }
}

#[cfg(not(feature = "desktop"))]
fn notify(summary: &str, body: &str, _path: &std::path::Path) {
    tracing::info!(%summary, %body, "notification (desktop feature off)");
}

#[cfg(target_os = "linux")]
fn install(cli: &Cli) -> Result<()> {
    let exe = std::env::current_exe().context("current_exe")?;
    let cfg = config_path(cli);
    let home = std::env::var("HOME").context("HOME")?;
    let dir = PathBuf::from(home).join(".config/systemd/user");
    std::fs::create_dir_all(&dir)?;
    let unit = format!(
        "[Unit]\nDescription=Folio Sync Daemon\nAfter=network-online.target\n\n\
         [Service]\nExecStart={} --config {}\nRestart=on-failure\n\n\
         [Install]\nWantedBy=default.target\n",
        exe.display(),
        cfg.display()
    );
    let unit_path = dir.join("foliosyncd.service");
    std::fs::write(&unit_path, unit)?;
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "enable", "--now", "foliosyncd.service"])
        .status();
    println!(
        "已安装开机自启（systemd user unit）: {}",
        unit_path.display()
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn uninstall(_cli: &Cli) -> Result<()> {
    let home = std::env::var("HOME").context("HOME")?;
    let unit = PathBuf::from(home).join(".config/systemd/user/foliosyncd.service");
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "disable", "--now", "foliosyncd.service"])
        .status();
    let _ = std::fs::remove_file(&unit);
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    println!("已移除开机自启: {}", unit.display());
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn install(_cli: &Cli) -> Result<()> {
    println!(
        "本构建仅内置 Linux systemd user 自启；macOS 请配置 LaunchAgent、Windows 请配置计划任务。"
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn uninstall(_cli: &Cli) -> Result<()> {
    println!("本构建仅内置 Linux systemd user 自启；请手动移除对应平台的自启项。");
    Ok(())
}

fn main() -> Result<()> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let _ = tracing_subscriber::fmt().with_target(false).try_init();
    let cli = Cli::parse();
    match cli.cmd {
        Some(Cmd::SyncOnce) => {
            let ctx = setup(&cli)?;
            run_cycle(&ctx)
        }
        Some(Cmd::Wizard) | Some(Cmd::Config) => {
            let path = config_path(&cli);
            #[cfg(feature = "desktop")]
            {
                let _ = desktop::run(&path)?;
                println!("配置已写入 {}", path.display());
                Ok(())
            }
            #[cfg(not(feature = "desktop"))]
            {
                eprintln!("配置向导需要 --features desktop 构建");
                let _ = path;
                Ok(())
            }
        }
        Some(Cmd::Install) => install(&cli),
        Some(Cmd::Uninstall) => uninstall(&cli),
        None => run_daemon(&cli),
    }
}
