//! 同步引擎：本地扫描、push（上传缺失块 + CAS commit + 冲突副本）、pull（下载 + 原子替换）。
//!
//! 数据正确性以**版本链**为准（`parent_version` 乐观并发）；冲突生成副本、不静默覆盖。

use std::collections::HashSet;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};

use crate::chunk;
use crate::config::Config;
use crate::dto::ChunkRefDto;
use crate::http::{CommitOutcome, SyncClient};
use crate::state::StateStore;

/// push 结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
    /// 远端已最新。
    UpToDate,
    /// 已提交新版本。
    Committed(i64),
    /// 冲突已生成副本（远端 master 未覆盖）。
    ConflictCopy(String),
}

/// 通配符匹配：`*` 匹配任意非 `/` 字符；`**` 匹配任意字符（含 `/`）；`?` 匹配单个非 `/` 字符。
pub fn glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    fn rec(p: &[char], t: &[char]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        if p[0] == '*' {
            if p.get(1) == Some(&'*') {
                if rec(&p[2..], t) {
                    return true;
                }
                if !t.is_empty() && rec(p, &t[1..]) {
                    return true;
                }
                return false;
            }
            if rec(&p[1..], t) {
                return true;
            }
            if !t.is_empty() && t[0] != '/' && rec(p, &t[1..]) {
                return true;
            }
            return false;
        }
        if t.is_empty() {
            return false;
        }
        if p[0] == '?' {
            if t[0] == '/' {
                return false;
            }
            return rec(&p[1..], &t[1..]);
        }
        p[0] == t[0] && rec(&p[1..], &t[1..])
    }
    rec(&p, &t)
}

fn has_glob(p: &str) -> bool {
    p.contains('*') || p.contains('?')
}

/// 排除规则匹配（`rel` 为相对同步根的路径，无前导 `/`）。
fn rule_match(pat: &str, rel: &str) -> bool {
    if pat.is_empty() {
        return false;
    }
    if has_glob(pat) {
        if pat.contains('/') {
            glob_match(pat, rel)
        } else {
            // 不含 `/` 的通配模式匹配任意路径段（如 `*.tmp` 匹配 `dir/b.tmp`）。
            rel.split('/').any(|seg| glob_match(pat, seg))
        }
    } else if pat.contains('/') {
        let p = pat.trim_matches('/');
        rel == p || rel.starts_with(&format!("{p}/")) || rel.contains(pat)
    } else {
        rel.contains(pat)
    }
}

/// 包含规则匹配。
fn include_match(pat: &str, rel: &str) -> bool {
    if pat.is_empty() {
        return false;
    }
    if has_glob(pat) {
        if pat.contains('/') {
            glob_match(pat, rel)
        } else {
            rel.split('/').any(|seg| glob_match(pat, seg))
        }
    } else {
        let p = pat.trim_matches('/');
        rel == p || rel.starts_with(&format!("{p}/")) || rel.split('/').any(|s| s == p)
    }
}

/// 选择性同步判定：`rel` 是否应被同步（排除优先；`include` 空 = 全部）。
pub fn path_selected(cfg: &Config, rel: &str) -> bool {
    if cfg.exclude.iter().any(|p| rule_match(p, rel)) {
        return false;
    }
    if cfg.include.is_empty() {
        return true;
    }
    cfg.include.iter().any(|p| include_match(p, rel))
}

/// 目录是否可整棵剪枝（不进入）。
pub fn dir_pruned(cfg: &Config, dir_rel: &str) -> bool {
    let dir_excluded = cfg.exclude.iter().any(|p| {
        if rule_match(p, dir_rel) {
            return true;
        }
        // 形如 `dir/**` 的规则：目录本身匹配规则前缀 → 整棵剪枝。
        if let Some(prefix) = p.strip_suffix("/**") {
            return prefix.trim_matches('/') == dir_rel;
        }
        false
    });
    if dir_excluded {
        return true;
    }
    if cfg.include.is_empty() {
        return false;
    }
    // include 有通配符时保守不剪枝；否则仅当目录与某 include 有前缀关系时进入。
    if cfg.include.iter().any(|p| has_glob(p)) {
        return false;
    }
    !cfg.include.iter().any(|p| {
        let q = p.trim_matches('/');
        dir_rel == q
            || dir_rel.starts_with(&format!("{q}/"))
            || q.starts_with(&format!("{dir_rel}/"))
    })
}

/// 递归扫描本地目录（按 include/exclude 选择性过滤），返回文件路径列表。
pub fn scan_local(root: &Path, cfg: &Config) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            // 内部状态/临时文件绝不参与同步。
            if rel.contains(".foliosyncd") || rel.ends_with(".foliotmp") {
                continue;
            }
            match entry.file_type() {
                Ok(ft) if ft.is_dir() && !dir_pruned(cfg, &rel) => stack.push(path),
                Ok(ft) if ft.is_file() && path_selected(cfg, &rel) => out.push(path),
                _ => {}
            }
        }
    }
    Ok(out)
}

fn remote_path(root: &Path, file: &Path, remote_root: &str) -> String {
    let rel = file
        .strip_prefix(root)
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

/// 冲突副本命名：`name (conflict from <host> <ts>).ext`。
pub fn conflict_name(remote: &str, host: &str) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (dir, name) = match remote.rfind('/') {
        Some(i) => (&remote[..=i], &remote[i + 1..]),
        None => ("", remote),
    };
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    format!("{dir}{stem} (conflict from {host} {ts}){ext}")
}

fn throttle(bps: u64, bytes: usize) {
    if bps > 0 {
        let secs = bytes as f64 / bps as f64;
        std::thread::sleep(Duration::from_secs_f64(secs));
    }
}

fn commit_known(
    client: &SyncClient,
    path: &str,
    parent: i64,
    chunks: &[ChunkRefDto],
) -> Result<i64> {
    match client.commit(path, parent, chunks)? {
        CommitOutcome::Known(v) => Ok(v),
        CommitOutcome::Conflict(cur) => Err(anyhow!(
            "unexpected conflict at {path}: parent={parent} current={cur}"
        )),
    }
}

/// push 单个本地文件到远端路径。
pub fn push_file(
    client: &SyncClient,
    state: &StateStore,
    local: &Path,
    remote: &str,
    host: &str,
    cfg: &Config,
) -> Result<PushOutcome> {
    let chunks = chunk::chunk_file(local)?;
    let hashes: Vec<String> = chunks.iter().map(|c| c.hash.clone()).collect();
    let missing: HashSet<String> = client.missing(&hashes)?.into_iter().collect();
    let tasks: Vec<(String, u64, u32)> = chunks
        .iter()
        .filter(|c| missing.contains(&c.hash))
        .map(|c| (c.hash.clone(), c.offset, c.length))
        .collect();
    if !tasks.is_empty() {
        // P8.3：并发块上传（默认 4）。任一块失败即整体返回 Err，不提交元数据。
        let conc = cfg.upload_concurrency.max(1).min(tasks.len());
        let per_thread = tasks.len().div_ceil(conc);
        let mut first_err: Option<String> = None;
        std::thread::scope(|sc| {
            let mut handles = Vec::new();
            for batch in tasks.chunks(per_thread) {
                if batch.is_empty() {
                    continue;
                }
                handles.push(sc.spawn(move || {
                    for (hash, offset, length) in batch {
                        let bytes = chunk::read_block(local, *offset, *length)?;
                        client.put_block(hash, &bytes)?;
                        throttle(cfg.upload_limit_bps, bytes.len());
                    }
                    Ok::<(), anyhow::Error>(())
                }));
            }
            for h in handles {
                if let Err(e) = h
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("upload thread panicked")))
                {
                    if first_err.is_none() {
                        first_err = Some(e.to_string());
                    }
                }
            }
        });
        if let Some(e) = first_err {
            bail!("upload missing blocks failed: {e}");
        }
    }
    let remote_m = client.manifest(remote, None)?;
    let base = state.get(remote)?.map(|s| s.version_id).unwrap_or(0);
    let chash = chunk::file_blake3(local)?;

    if remote_m.version_id == 0 {
        let vid = commit_known(client, remote, 0, &chunks)?;
        state.set(remote, vid, &chash)?;
        return Ok(PushOutcome::Committed(vid));
    }
    if remote_m.chunk_list == chunks {
        state.set(remote, remote_m.version_id, &chash)?;
        return Ok(PushOutcome::UpToDate);
    }
    if base == remote_m.version_id {
        match client.commit(remote, remote_m.version_id, &chunks)? {
            CommitOutcome::Known(vid) => {
                state.set(remote, vid, &chash)?;
                return Ok(PushOutcome::Committed(vid));
            }
            CommitOutcome::Conflict(_) => { /* 落入冲突副本 */ }
        }
    }
    // 冲突：生成副本（远端 master 不被覆盖）。
    let copy = conflict_name(remote, host);
    let vid = commit_known(client, &copy, 0, &chunks)?;
    state.set(&copy, vid, &chash)?;
    Ok(PushOutcome::ConflictCopy(copy))
}

/// pull 单个远端路径到本地文件（远端更新则下载并**原子替换**）。
pub fn pull_file(
    client: &SyncClient,
    state: &StateStore,
    local: &Path,
    remote: &str,
    cfg: &Config,
) -> Result<Option<i64>> {
    let m = client.manifest(remote, None)?;
    if m.version_id == 0 {
        return Ok(None);
    }
    if let Some(k) = state.get(remote)? {
        if k.version_id == m.version_id {
            return Ok(Some(m.version_id));
        }
    }
    // 下载到同目录临时文件，写完后原子 rename 覆盖本地。
    if let Some(parent) = local.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = {
        let mut p = local.as_os_str().to_owned();
        p.push(".foliotmp");
        PathBuf::from(p)
    };
    {
        let mut f = std::fs::File::create(&tmp)?;
        for c in &m.chunk_list {
            let bytes = client.get_block(&c.hash)?;
            throttle(cfg.download_limit_bps, bytes.len());
            f.seek(SeekFrom::Start(c.offset))?;
            f.write_all(&bytes)?;
        }
        f.sync_all().ok();
    }
    std::fs::rename(&tmp, local)?;
    let chash = chunk::file_blake3(local)?;
    state.set(remote, m.version_id, &chash)?;
    Ok(Some(m.version_id))
}

/// push 本地目录下所有文件（返回每个文件相对远端路径与结果）。
pub fn push_dir(
    client: &SyncClient,
    state: &StateStore,
    local_root: &Path,
    host: &str,
    cfg: &Config,
    remote_root: &str,
) -> Result<Vec<(String, PushOutcome)>> {
    let mut results = Vec::new();
    for file in scan_local(local_root, cfg)? {
        let remote = remote_path(local_root, &file, remote_root);
        match push_file(client, state, &file, &remote, host, cfg) {
            Ok(outcome) => results.push((remote, outcome)),
            Err(e) => return Err(anyhow!("push {remote}: {e}")),
        }
    }
    Ok(results)
}

/// pull 汇总。
#[derive(Debug, Default, Clone)]
pub struct PullSummary {
    /// 下载（新增或更新）的文件数。
    pub downloaded: usize,
    /// 因远端删除而移到备份目录的文件数。
    pub deleted_backup: usize,
}

fn join_remote(root: &str, name: &str) -> String {
    if root.ends_with('/') {
        format!("{root}{name}")
    } else {
        format!("{root}/{name}")
    }
}

fn is_direct_child(root: &str, path: &str) -> bool {
    let rem = if root == "/" {
        path.strip_prefix('/')
    } else {
        path.strip_prefix(root)
            .map(|r| r.strip_prefix('/').unwrap_or(r))
    };
    matches!(rem, Some(r) if !r.is_empty() && !r.contains('/'))
}

fn deleted_backup_dir() -> PathBuf {
    let home = crate::config::home_dir();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let base = home.join(".foliosyncd");
    let deleted = base.join("deleted");
    let dir = deleted.join(ts.to_string());
    let _ = std::fs::create_dir_all(&dir);
    // ~/.foliosyncd 及其 deleted/ 继承 700 权限，避免其他用户读取备份。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for p in [&base, &deleted, &dir] {
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
        }
    }
    dir
}

/// pull 远端目录（第一版仅直接子文件）：
/// - 远端新建 / 版本更新 → 下载替换本地；
/// - 远端删除（state 有、/list 无、本地有）→ 本地移到 `~/.foliosyncd/deleted/<ts>/`（不静默删除）；
/// - 本地删除（state 有、本地无、远端还在）→ 不复活、也不 push 删除（第一版）。
pub fn pull_dir(
    client: &SyncClient,
    state: &StateStore,
    local_root: &Path,
    remote_root: &str,
    cfg: &Config,
) -> Result<PullSummary> {
    let entries = client.list(remote_root, 1)?;
    let remote_names: HashSet<String> = entries.iter().map(|e| e.name.clone()).collect();
    let mut summary = PullSummary::default();

    for e in &entries {
        if e.kind != "file" {
            continue; // 第一版：仅同步根目录直接子文件
        }
        let remote = join_remote(remote_root, &e.name);
        let local = local_root.join(&e.name);
        if state.has_local_delete(&remote)? {
            continue; // 本地主动删除，等待 push 墓碑，不从远端拉回
        }
        match state.get(&remote)? {
            None => {
                // 本地有、无同步状态 → 可能本地新增；交给 push（会走冲突副本），不覆盖。
                if local.exists() {
                    continue;
                }
                // 远端新建、本地无 → 下载
            }
            Some(st) => {
                if !local.exists() {
                    continue; // 本地已删除：不复活、不 push 删除
                }
                if st.version_id == e.version_id {
                    continue; // 已最新
                }
                // 远端更新：仅当本地自上次同步未改动时才覆盖；否则交给 push 冲突处理。
                let local_hash = chunk::file_blake3(&local).unwrap_or_default();
                if local_hash != st.content_hash {
                    continue;
                }
            }
        }
        match pull_file(client, state, &local, &remote, cfg) {
            Ok(Some(_)) => summary.downloaded += 1,
            Ok(None) => {}
            Err(err) => return Err(anyhow!("pull {remote}: {err}")),
        }
    }

    // 远端删除检测（仅直接子项）
    let backup = deleted_backup_dir();
    for (path, _st) in state.all()? {
        if !is_direct_child(remote_root, &path) {
            continue;
        }
        let name = path.rsplit('/').next().unwrap_or("").to_string();
        if name.is_empty() || remote_names.contains(&name) {
            continue;
        }
        let local = local_root.join(&name);
        if local.exists() {
            std::fs::create_dir_all(&backup).ok();
            let dst = backup.join(&name);
            if std::fs::rename(&local, &dst).is_ok() {
                summary.deleted_backup += 1;
            }
            state.remove(&path)?;
        } else {
            state.remove(&path)?;
        }
    }
    Ok(summary)
}

fn relative_under<'a>(root: &str, path: &'a str) -> Option<&'a str> {
    if root == "/" {
        path.strip_prefix('/')
    } else {
        path.strip_prefix(root).and_then(|r| r.strip_prefix('/'))
    }
}

/// 递归 pull 远端目录（含子目录）：下载新增/更新、删除→本地备份；本地删除不复活、不 push 删除。
/// 第一版覆盖：子目录中文件的新增/更新/删除；整目录远端删除 → 整个本地子目录移入备份。
pub fn pull_tree(
    client: &SyncClient,
    state: &StateStore,
    local_root: &Path,
    remote_root: &str,
    cfg: &Config,
) -> Result<PullSummary> {
    let entries = client.list(remote_root, 1)?;
    let names: HashSet<String> = entries.iter().map(|e| e.name.clone()).collect();
    let mut sum = PullSummary::default();

    for e in &entries {
        let remote = join_remote(remote_root, &e.name);
        let local = local_root.join(&e.name);
        let rel = remote
            .trim_start_matches('/')
            .strip_prefix(remote_root.trim_start_matches('/'))
            .map(|r| r.trim_start_matches('/').to_string())
            .unwrap_or_else(|| e.name.clone());
        if e.kind == "dir" {
            if dir_pruned(cfg, &rel) {
                continue;
            }
            std::fs::create_dir_all(&local).ok();
            let sub = pull_tree(client, state, &local, &remote, cfg)?;
            sum.downloaded += sub.downloaded;
            sum.deleted_backup += sub.deleted_backup;
            continue;
        }
        if !path_selected(cfg, &rel) {
            continue;
        }
        match state.get(&remote)? {
            None => {
                if local.exists() {
                    continue; // 本地有、无状态 → 交给 push（冲突副本）
                }
            }
            Some(st) => {
                if !local.exists() {
                    continue; // 本地已删除：不复活
                }
                if st.version_id == e.version_id {
                    continue;
                }
                let lh = chunk::file_blake3(&local).unwrap_or_default();
                if lh != st.content_hash {
                    continue; // 本地有改动 → 交给 push
                }
            }
        }
        if let Some(p) = local.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        if pull_file(client, state, &local, &remote, cfg)?.is_some() {
            sum.downloaded += 1;
        }
    }

    // 远端删除检测（本目录的直接子项）
    let backup = deleted_backup_dir();
    let mut deleted_dirs: HashSet<String> = HashSet::new();
    for (path, _st) in state.all()? {
        let Some(rel) = relative_under(remote_root, &path) else {
            continue;
        };
        if !path_selected(cfg, rel) {
            continue;
        }
        let mut it = rel.splitn(2, '/');
        let first = it.next().unwrap_or("");
        let deeper = it.next();
        if first.is_empty() || names.contains(first) {
            continue; // 仍存在（文件或目录）
        }
        match deeper {
            None => {
                // 直接文件被远端删除 → 本地移备份
                let local = local_root.join(first);
                if local.is_file() {
                    std::fs::create_dir_all(&backup).ok();
                    let dst = backup.join(first);
                    if std::fs::rename(&local, &dst).is_ok() {
                        sum.deleted_backup += 1;
                    }
                }
                state.remove(&path)?;
            }
            Some(_) => {
                deleted_dirs.insert(first.to_string());
            }
        }
    }
    for d in deleted_dirs {
        let local = local_root.join(&d);
        if local.exists() {
            std::fs::create_dir_all(&backup).ok();
            let dst = backup.join(&d);
            if std::fs::rename(&local, &dst).is_ok() {
                sum.deleted_backup += 1;
            }
        }
        let base = join_remote(remote_root, &d);
        let prefix = format!("{base}/");
        for (path, _) in state.all()? {
            if path == base || path.starts_with(&prefix) {
                state.remove(&path)?;
            }
        }
    }
    Ok(sum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selective_sync_rules() {
        let cfg = Config {
            exclude: vec![
                "~$".to_string(),
                "*.tmp".to_string(),
                "build/**".to_string(),
            ],
            include: vec![],
            ..Config::default()
        };
        // 旧语义：无通配符按子串
        assert!(!path_selected(&cfg, "a/~$doc.docx"));
        assert!(!path_selected(&cfg, "dir/b.tmp")); // glob *.tmp
        assert!(!path_selected(&cfg, "build/x/y.o")); // glob build/**
        assert!(path_selected(&cfg, "src/main.rs"));
        // 目录剪枝
        assert!(dir_pruned(&cfg, "build"));
        assert!(!dir_pruned(&cfg, "src"));

        let cfg2 = Config {
            exclude: vec![],
            include: vec!["src".to_string()],
            ..Config::default()
        };
        assert!(path_selected(&cfg2, "src/main.rs"));
        assert!(!path_selected(&cfg2, "docs/a.md"));
        assert!(dir_pruned(&cfg2, "docs"));
        assert!(!dir_pruned(&cfg2, "src"));
    }

    #[test]
    fn conflict_name_format() {
        let n = conflict_name("/dir/doc.txt", "hostA");
        assert!(n.starts_with("/dir/doc (conflict from hostA "));
        assert!(n.ends_with(").txt"));
    }

    #[test]
    fn scan_respects_exclude() {
        let dir = std::env::temp_dir().join(format!("folio-client-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("keep.txt"), b"x").unwrap();
        std::fs::write(dir.join("sub/v.txt"), b"y").unwrap();
        std::fs::write(dir.join("~$lock.tmp"), b"z").unwrap();
        let cfg = Config {
            exclude: vec!["~$".to_string()],
            ..Config::default()
        };
        let files = scan_local(&dir, &cfg).unwrap();
        let rel: Vec<String> = files
            .iter()
            .map(|p| {
                p.strip_prefix(&dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert!(rel.contains(&"keep.txt".to_string()));
        assert!(rel.contains(&"sub/v.txt".to_string()));
        assert!(!rel.iter().any(|r| r.contains("~$")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
