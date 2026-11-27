//! 版本库差异数据源(方案 A):把「差异」面板接到 git / svn 的真实工作区改动。
//!
//! 左列(源码)= 版本库基线里的整文件:git 是 `HEAD:<path>`,svn 是 `-r BASE` 的内容;
//! 右列(改动后)= 磁盘上该文件的当前内容。二者都按整文件给出,因此 UI 的
//! `full_view` → `align_side_by_side` 能稳定产出左右并排,不再依赖从会话转录里
//! 反推「改动前整文件」(文件在会话之后又被改过时那条路会退化成片段合并 / 内联)。
//!
//! 约定:
//! - 只在本地会话(`host` 为空)且 `project_path` 是磁盘上的目录时探测,命令一律
//!   在后台线程调用(见 workbench 的 load task),绝不在每帧渲染里跑进程。
//! - status 给的是相对版本库根的路径,统一转成「版本库根 / 相对路径」的绝对路径
//!   作为文件 key:绝对路径在 `path_key` 里不挂项目前缀,UI 与快照两处算出的 key 一致。
//! - 探测 `.git` / `.svn` 时只往上找有限层,不遍历整个磁盘。
//! - 所有命令设超时、吞掉 stderr,单点失败只让该快照退回会话转录路径,不影响整面板。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::changes::{path_key, FileChanges, MergeBase};
use crate::diff::{diff_lines, LineTag};

/// 单个命令的超时,防止大仓库 / 卡住的 svn 把后台线程拖死
const CMD_TIMEOUT: Duration = Duration::from_secs(10);
/// 最多往上找几层 `.git` / `.svn`
const MAX_ROOT_SEARCH: usize = 6;
/// 单文件整内容上限,超过就不读(与 changes_view 的磁盘读取上限一致)
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcsKind {
    Git,
    Svn,
}

impl VcsKind {
    pub fn merge_base(self) -> MergeBase {
        match self {
            VcsKind::Git => MergeBase::Git,
            VcsKind::Svn => MergeBase::Svn,
        }
    }
}

/// 版本库里一份文件「改动前 / 改动后」的整文件快照
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VcsDiff {
    /// 归一化后的文件 key(与 `path_key` 同源,和 UI 选中的文件对齐)
    pub key: String,
    pub kind: VcsKind,
    /// 左列:版本库基线内容(新建文件为空串)
    pub old: String,
    /// 右列:工作区当前内容(删除文件为空串)
    pub new: String,
}

/// 一次探测的完整结果:版本库类型 + 工作区改动文件列表 + 每份文件的整文件内容。
/// `files` 已按版本库 status 构造好(保留会话里已记录的编辑引用,让「跳回消息」
/// 「逐次」仍可用),可直接作为差异面板的文件列表。
#[derive(Debug, Clone, Default)]
pub struct VcsSnapshot {
    pub kind: Option<VcsKind>,
    pub root: PathBuf,
    pub diffs: Vec<VcsDiff>,
    pub files: Vec<FileChanges>,
}

impl VcsSnapshot {
    pub fn unavailable() -> Self {
        Self::default()
    }

    pub fn is_available(&self) -> bool {
        self.kind.is_some()
    }

    pub fn diff_for(&self, key: &str) -> Option<&VcsDiff> {
        self.diffs.iter().find(|d| d.key == key)
    }
}

/// 探测项目根附近的版本库并抓取全部工作区改动。`session_files` 是会话转录里
/// 归好组的文件(用于保留编辑引用);任何一步失败都返回 `unavailable()`。
pub fn snapshot(project_path: &str, host: &str, session_files: Vec<FileChanges>) -> VcsSnapshot {
    if !host.is_empty() || project_path.is_empty() {
        return VcsSnapshot::unavailable();
    }
    let start = PathBuf::from(project_path);
    if !start.is_dir() {
        return VcsSnapshot::unavailable();
    }
    let Some((kind, root)) = detect(&start) else {
        return VcsSnapshot::unavailable();
    };
    match kind {
        VcsKind::Git => git_snapshot(&root, project_path, session_files),
        VcsKind::Svn => svn_snapshot(&root, project_path, session_files),
    }
}

/// 从 start 起(含)往上找 `.git` / `.svn`,返回版本库根
fn detect(start: &Path) -> Option<(VcsKind, PathBuf)> {
    let mut dir = Some(start);
    let mut depth = 0;
    while let Some(d) = dir {
        if d.join(".git").exists() {
            return Some((VcsKind::Git, d.to_path_buf()));
        }
        if d.join(".svn").exists() {
            return Some((VcsKind::Svn, d.to_path_buf()));
        }
        if depth >= MAX_ROOT_SEARCH {
            break;
        }
        depth += 1;
        dir = d.parent();
    }
    None
}

/// 跑一条命令拿 stdout;失败 / 超时 / 非零退出都返回 None
fn run(bin: &str, args: &[&str], cwd: &Path) -> Option<Vec<u8>> {
    let mut child = Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + CMD_TIMEOUT;
    let out = loop {
        match child.try_wait() {
            Ok(Some(_)) => break child.wait_with_output().ok(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }?;
    if !out.status.success() {
        return None;
    }
    Some(out.stdout)
}

fn run_text(bin: &str, args: &[&str], cwd: &Path) -> Option<String> {
    let bytes = run(bin, args, cwd)?;
    Some(normalize(&String::from_utf8_lossy(&bytes)))
}

/// 统一换行,保证左右两列不会因为 CRLF 被判成整文件不同
fn normalize(s: &str) -> String {
    s.replace("\r\n", "\n")
}

/// 把编辑后的整文件内容原子写回工作区文件:先写同目录的隐藏临时文件,
/// 再 rename 覆盖,避免半截文件。保存编辑与未来任何写盘都复用这一处。
pub fn write_worktree_file(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = path.with_file_name(format!(
        ".{}.hindsight-tmp",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    std::fs::write(&tmp, content.as_bytes())?;
    std::fs::rename(&tmp, path)
}

fn read_worktree(root: &Path, rel: &str) -> Option<String> {
    let p = root.join(rel);
    let meta = std::fs::metadata(&p).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(&p).ok()?;
    Some(normalize(&text))
}

/// 给一对 old/new 算净增删行数,供文件列表的 stat_badge
fn stats(old: &str, new: &str) -> (usize, usize) {
    diff_lines(old, new)
        .iter()
        .fold((0, 0), |(a, r), l| match l.tag {
            LineTag::Added => (a + 1, r),
            LineTag::Removed => (a, r + 1),
            LineTag::Context => (a, r),
        })
}

/// 一条 status 解析结果:相对版本库根的路径 + 基线内容 + 工作区内容
struct VcsEntry {
    rel: String,
    old: Option<String>,
    new: Option<String>,
}

/// status 条目 → 绝对文件路径(key 用绝对路径,UI 与快照同源)
fn abs_path(root: &Path, rel: &str) -> String {
    root.join(rel).to_string_lossy().replace('\\', "/")
}

/// 把 status 解析出的文件补成 `FileChanges`。已存在的(会话里改过的)保留其
/// `edits` 引用,只补 / 重算改动量与 created/deleted;新出现的按 status 造一条。
fn merge_into_files(
    mut session_files: Vec<FileChanges>,
    entries: &[VcsEntry],
    root: &Path,
    project_path: &str,
) -> Vec<FileChanges> {
    let mut by_key: std::collections::HashMap<String, FileChanges> = session_files
        .drain(..)
        .map(|f| (path_key(&f.path, project_path), f))
        .collect();
    let mut out: Vec<FileChanges> = Vec::new();
    for e in entries {
        let display = abs_path(root, &e.rel);
        let key = path_key(&display, project_path);
        let (old, new) = match (&e.old, &e.new) {
            (Some(o), Some(n)) => (o.as_str(), n.as_str()),
            (Some(o), None) => (o.as_str(), ""),
            (None, Some(n)) => ("", n.as_str()),
            (None, None) => continue,
        };
        let (added, removed) = stats(old, new);
        let mut f = by_key.remove(&key).unwrap_or_else(|| FileChanges {
            path: display.clone(),
            edits: Vec::new(),
            added: 0,
            removed: 0,
            created: false,
            deleted: false,
            scratch: false,
        });
        // 会话路径可能是相对 / 别名,统一换成绝对路径,避免 read_disk 定位偏差
        f.path = display.clone();
        f.added = added;
        f.removed = removed;
        f.created = e.old.is_none() && e.new.is_some();
        f.deleted = e.old.is_some() && e.new.is_none();
        out.push(f);
    }
    // status 里没出现、但会话记录过的文件(已提交或已还原)仍保留,避免丢历史
    for (_, mut f) in by_key {
        if !f.edits.is_empty() {
            f.added = 0;
            f.removed = 0;
            f.created = false;
            f.deleted = false;
            out.push(f);
        }
    }
    out.sort_by_key(|f| std::cmp::Reverse(f.added + f.removed));
    out
}

fn build_snapshot(
    kind: VcsKind,
    root: &Path,
    project_path: &str,
    entries: Vec<VcsEntry>,
    session_files: Vec<FileChanges>,
) -> VcsSnapshot {
    let diffs: Vec<VcsDiff> = entries
        .iter()
        .map(|e| VcsDiff {
            key: path_key(&abs_path(root, &e.rel), project_path),
            kind,
            old: e.old.clone().unwrap_or_default(),
            new: e.new.clone().unwrap_or_default(),
        })
        .collect();
    let files = merge_into_files(session_files, &entries, root, project_path);
    VcsSnapshot {
        kind: Some(kind),
        root: root.to_path_buf(),
        diffs,
        files,
    }
}

fn git_snapshot(root: &Path, project_path: &str, session_files: Vec<FileChanges>) -> VcsSnapshot {
    let Some(status) = run_text("git", &["status", "--porcelain=v1", "-z", "-uall"], root) else {
        return VcsSnapshot::unavailable();
    };
    let entries: Vec<VcsEntry> = parse_git_status(&status)
        .into_iter()
        .filter_map(|(rel, deleted)| {
            let worktree = if deleted {
                None
            } else {
                read_worktree(root, &rel)
            };
            let base = git_head_file(root, &rel);
            if base.is_none() && worktree.is_none() {
                return None;
            }
            Some(VcsEntry {
                rel,
                old: base,
                new: worktree,
            })
        })
        .collect();
    // 即使 status 为空,只要 .git 在就算「已接入」,让面板明确处于 VCS 模式
    build_snapshot(VcsKind::Git, root, project_path, entries, session_files)
}

/// 取 HEAD 里的整文件;新建 / 不在 HEAD 里的返回 None
fn git_head_file(root: &Path, rel: &str) -> Option<String> {
    let spec = format!("HEAD:{rel}");
    run_text("git", &["show", &spec], root)
}

/// 解析 `git status --porcelain=v1 -z`:每条是 `XY <path>`(`\0` 分隔),
/// 重命名 / 复制会多跟一个原始路径 `\0` 字段,这里成对消费,只取目标路径。
fn parse_git_status(raw: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut it = raw.split('\0').filter(|s| !s.is_empty());
    while let Some(rec) = it.next() {
        if rec.len() < 3 {
            continue;
        }
        let x = rec.as_bytes()[0];
        let y = rec.as_bytes()[1];
        let path = rec[3..].to_string();
        if x == b'R' || x == b'C' || y == b'R' || y == b'C' {
            let _orig = it.next(); // 原始路径字段,消费掉
        }
        if path.is_empty() {
            continue;
        }
        let deleted = y == b'D' || x == b'D';
        out.push((path, deleted));
    }
    out
}

fn svn_snapshot(root: &Path, project_path: &str, session_files: Vec<FileChanges>) -> VcsSnapshot {
    let Some(status) = run_text("svn", &["status", "--xml"], root) else {
        return VcsSnapshot::unavailable();
    };
    let entries: Vec<VcsEntry> = parse_svn_status(&status)
        .into_iter()
        .filter_map(|(rel, deleted)| {
            let worktree = if deleted {
                None
            } else {
                read_worktree(root, &rel)
            };
            let base = svn_base_file(root, &rel);
            if base.is_none() && worktree.is_none() {
                return None;
            }
            Some(VcsEntry {
                rel,
                old: base,
                new: worktree,
            })
        })
        .collect();
    build_snapshot(VcsKind::Svn, root, project_path, entries, session_files)
}

/// 取 svn BASE(= 上次更新 / 提交时的 pristine)整文件
fn svn_base_file(root: &Path, rel: &str) -> Option<String> {
    run_text("svn", &["cat", "-r", "BASE", rel], root)
}

/// 极简 svn status --xml 解析:抽出每个 `<entry path=...>` 的 path 和
/// `wc-status item=...`,只保留 added/modified/replaced/deleted/conflicted 等项。
fn parse_svn_status(xml: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for chunk in xml.split("<entry").skip(1) {
        let Some(path) = attr(chunk, "path=") else {
            continue;
        };
        let item = chunk
            .split("item=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap_or("");
        if !matches!(
            item,
            "added" | "modified" | "replaced" | "deleted" | "conflicted" | "merged"
        ) {
            continue;
        }
        let rel = path.replace('\\', "/");
        if !rel.is_empty() {
            out.push((rel, item == "deleted"));
        }
    }
    out
}

fn attr<'a>(chunk: &'a str, key: &str) -> Option<&'a str> {
    let ix = chunk.find(key)? + key.len();
    let rest = &chunk[ix..];
    let quote = rest.as_bytes().first().copied()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let inner = &rest[1..];
    let end = inner.find(quote as char)?;
    Some(&inner[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_unifies_crlf() {
        assert_eq!(normalize("a\r\nb\r\n"), "a\nb\n");
        assert_eq!(normalize("a\nb\n"), "a\nb\n");
    }

    #[test]
    fn stats_count_added_and_removed() {
        assert_eq!(stats("a\nb\n", "a\nc\nd\n"), (2, 1));
        assert_eq!(stats("", "x\n"), (1, 0));
        assert_eq!(stats("x\n", ""), (0, 1));
    }

    #[test]
    fn git_status_parses_modified_untracked_deleted() {
        let raw = " M src/a.rs\0 D src/b.rs\0?? src/c.rs\0";
        let parsed = parse_git_status(raw);
        assert_eq!(parsed[0], ("src/a.rs".into(), false));
        assert_eq!(parsed[1], ("src/b.rs".into(), true));
        assert_eq!(parsed[2], ("src/c.rs".into(), false));
    }

    #[test]
    fn git_status_skips_rename_orig_field() {
        let raw = "R  new.rs\0old.rs\0 M z.rs\0";
        let parsed = parse_git_status(raw);
        assert_eq!(
            parsed,
            vec![("new.rs".into(), false), ("z.rs".into(), false)]
        );
    }

    #[test]
    fn svn_status_parses_modified_and_added() {
        let xml = r#"<?xml version="1.0"?><status><target path="."><entry path="a.rs"><wc-status item="modified"/></entry><entry path="b.rs"><wc-status item="added"/></entry><entry path="c.rs"><wc-status item="normal"/></entry></target></status>"#;
        let parsed = parse_svn_status(xml);
        assert_eq!(parsed, vec![("a.rs".into(), false), ("b.rs".into(), false)]);
    }

    #[test]
    fn attr_reads_quoted_value() {
        assert_eq!(attr("  path=\"src/a.rs\" foo", "path="), Some("src/a.rs"));
    }

    #[test]
    fn snapshot_refuses_remote_and_empty_root() {
        assert!(!snapshot("", "", vec![]).is_available());
        assert!(!snapshot("/somewhere", "devbox", vec![]).is_available());
        assert!(!snapshot("/definitely/not/a/real/path/xyz", "", vec![]).is_available());
    }

    #[test]
    fn build_snapshot_aligns_session_edits_and_diff_key() {
        let existing = FileChanges {
            path: "/proj/src/a.rs".into(),
            edits: vec![],
            added: 0,
            removed: 0,
            created: false,
            deleted: false,
            scratch: false,
        };
        let entries = vec![VcsEntry {
            rel: "src/a.rs".into(),
            old: Some("a\nb\n".into()),
            new: Some("a\nc\n".into()),
        }];
        let snap = build_snapshot(
            VcsKind::Git,
            Path::new("/proj"),
            "/proj",
            entries,
            vec![existing],
        );
        assert_eq!(snap.kind, Some(VcsKind::Git));
        assert_eq!(snap.files.len(), 1);
        assert_eq!(snap.files[0].added, 1);
        assert_eq!(snap.files[0].removed, 1);
        // UI 用 path_key(绝对路径, project_path 基准) 查快照,须命中
        let key = path_key("/proj/src/a.rs", "/proj");
        let d = snap.diff_for(&key).expect("diff for changed file");
        assert_eq!(d.old, "a\nb\n");
        assert_eq!(d.new, "a\nc\n");
        assert_eq!(d.kind, VcsKind::Git);
    }

    #[test]
    fn diff_key_ignores_drive_case_on_windows() {
        // 绝对路径在 path_key 里不挂前缀,两处大小写不同仍应归一到同一个 key
        let a = path_key("C:/Proj/src/a.rs", "");
        let b = path_key("c:/proj/src/a.rs", "");
        assert_eq!(a, b);
    }

    /// 端到端:临时目录建真实 git 仓库 → 提交基线 → 改文件 → snapshot 应给出
    /// 左=HEAD 源码、右=工作区当前内容,且 key 与 UI 的 path_key 对齐。
    /// 没装 git 的环境直接跳过,不误报失败。
    #[test]
    fn write_worktree_file_writes_content_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.rs");
        std::fs::write(&p, "old\n").unwrap();
        write_worktree_file(&p, "new\nline2\n").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new\nline2\n");
        // 临时文件不应残留
        let tmp = dir.path().join(".a.rs.hindsight-tmp");
        assert!(!tmp.exists(), "原子写的临时文件须被 rename 清理");
    }

    #[test]
    fn git_snapshot_end_to_end_modified_and_untracked() {
        let git = |dir: &Path, args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        if git(root, &["init", "-q"])
            .map(|s| !s.success())
            .unwrap_or(true)
        {
            return; // git 不可用,跳过
        }
        std::fs::write(root.join("a.rs"), "line1\nline2\n").unwrap();
        let _ = git(root, &["add", "a.rs"]);
        let _ = git(root, &["commit", "-qm", "base"]);
        // 工作区改动:把 line2 改成 line2b,再加一行;另放一个未跟踪新文件
        std::fs::write(root.join("a.rs"), "line1\nline2b\nline3\n").unwrap();
        std::fs::write(root.join("new.rs"), "brand new\n").unwrap();

        let root_str = root.to_string_lossy().replace('\\', "/");
        let snap = snapshot(&root_str, "", vec![]);
        assert_eq!(snap.kind, Some(VcsKind::Git), "应识别为 git 仓库");

        let ka = path_key(&abs_path(root, "a.rs"), &root_str);
        let da = snap.diff_for(&ka).expect("a.rs 应有 diff");
        assert_eq!(da.old, "line1\nline2\n", "左列须是 HEAD 源码");
        assert_eq!(da.new, "line1\nline2b\nline3\n", "右列须是工作区当前内容");

        let kn = path_key(&abs_path(root, "new.rs"), &root_str);
        let dn = snap.diff_for(&kn).expect("未跟踪新文件应有 diff");
        assert_eq!(dn.old, "", "新文件左列为空");
        assert_eq!(dn.new, "brand new\n", "新文件右列为工作区内容");

        // 文件列表来自 status,包含改动 + 未跟踪
        assert!(snap.files.len() >= 2);
        let fa = snap
            .files
            .iter()
            .find(|f| f.path.ends_with("a.rs"))
            .unwrap();
        assert_eq!(fa.added, 2);
        assert_eq!(fa.removed, 1);
        let fn_ = snap
            .files
            .iter()
            .find(|f| f.path.ends_with("new.rs"))
            .unwrap();
        assert!(fn_.created, "未跟踪文件应标记 created");
    }
}
