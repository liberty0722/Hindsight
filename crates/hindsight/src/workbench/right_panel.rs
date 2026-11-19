// 设计文档 docs/ai-coding-layout-design.md「B 方案」分步实施的**第一步**:右区常驻
// 功能区的数据 / 状态层。GPUI 渲染接线(单横条顶栏 / 左右分栏 / 右区模式栏头 /
// 输入节点条)属于第二步——文档把聊天页主窗口布局列为最高风险,要求分步、每步过
// 回归与自截图复核。本模块刻意不依赖 gpui,全部是可确定性单测的纯逻辑;接线前允许
// 未使用(二进制 crate 的 dead_code 检查),故模块级放行,第二步接线后删除本属性。
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::Path;

use hindsight_core::chat::{ChatMessage, ChatRole};

// ---- B19 / 决策 3:右区模式注册表(一期两模式 + [＋] 占位,不堆实现) ----

/// 右功能区当前显示哪一种视图,注册表见 `mode_meta`。
/// 决策 3:一期只实现 FileBrowser / Diff 两项;[＋] 仅占位,以后加模式 = 加一个变体 + 一个视图。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RightPanelMode {
    #[default]
    FileBrowser,
    Diff,
}

impl RightPanelMode {
    /// 一期只暴露这两个;`ALL` 供栏头左段遍历生成纯文字项。
    pub const ALL: [Self; 2] = [Self::FileBrowser, Self::Diff];

    /// UI 层再过 i18n;这里保持纯数据,不耦合 crate::i18n。
    pub fn label(self) -> &'static str {
        match self {
            Self::FileBrowser => "File browser",
            Self::Diff => "Diff",
        }
    }
}

/// 栏头右段该摆哪组操作(文件浏览放目录名/搜/收树,差异放统计/跳回/聚焦)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightOps {
    FileBrowserOps,
    DiffOps,
}

/// 主体视图形态(树+只读预览 / 占满并排 diff)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightView {
    TreeAndPreview,
    SideBySideDiff,
}

/// 注册表项元数据,对应文档「{标题, 栏头右段操作, 主体视图, 是否带树, 状态记忆 key}」。
#[derive(Debug, Clone, Copy)]
pub struct ModeMeta {
    pub title: &'static str,
    pub right_ops: RightOps,
    pub view: RightView,
    pub has_dir_tree: bool,
    pub state_key: &'static str,
}

pub fn mode_meta(mode: RightPanelMode) -> ModeMeta {
    match mode {
        RightPanelMode::FileBrowser => ModeMeta {
            title: "File browser",
            right_ops: RightOps::FileBrowserOps,
            view: RightView::TreeAndPreview,
            has_dir_tree: true,
            state_key: "right_panel:file_browser",
        },
        // 选项 A / 差异模式:不带目录树,右区占满 ≈708 → 每侧 354 ≥300 真并排。
        RightPanelMode::Diff => ModeMeta {
            title: "Diff",
            right_ops: RightOps::DiffOps,
            view: RightView::SideBySideDiff,
            has_dir_tree: false,
            state_key: "right_panel:diff",
        },
    }
}

// ---- B15 / 决策 4:目录树按需展开 + 忽略 target/ 等 ----

/// 忽略的目录名(Hindsight 是 Rust 仓含 target/;决策 4)。文件不按目录名过滤。
pub const IGNORED_DIRS: &[&str] = &["target", ".git", "node_modules", ".svn", ".hg"];

/// 按需展开时是否跳过该目录。仅对目录生效。
pub fn should_ignore_dir(name: &str) -> bool {
    IGNORED_DIRS.contains(&name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirEntryKind {
    Dir,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub kind: DirEntryKind,
}

/// 只读列出一层目录(按需展开:不递归整仓)。过滤忽略目录与点开头的隐藏项,
/// 文件夹在前、同类按名字排序。出错(不存在/无权限/超大回退)返回空,由 UI 走既有回退。
pub fn list_dir_on_demand(dir: &Path) -> Vec<DirEntry> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<DirEntry> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None; // 隐藏项(含 .git)按需不展开
            }
            let ft = e.file_type().ok()?;
            let kind = if ft.is_dir() {
                if should_ignore_dir(&name) {
                    return None;
                }
                DirEntryKind::Dir
            } else {
                DirEntryKind::File
            };
            Some(DirEntry { name, kind })
        })
        .collect();
    // 文件夹在前,再按名字;让 docs/ src/ web/ 排在 README.md / Cargo.toml 前
    out.sort_by(|a, b| {
        let rank = |k: DirEntryKind| match k {
            DirEntryKind::Dir => 0u8,
            DirEntryKind::File => 1u8,
        };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

// ---- B18 / 决策 7:输入节点条(横向常驻 + 点开浮层,>12 轮折叠) ----

/// 一次用户输入 = 一个节点。`message_index` 对应原 messages 下标,供跳转定位复用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputNode {
    pub message_index: usize,
    pub summary: String,
    pub timestamp_ms: i64,
}

/// 栏头 / 浮层需要的节点条:`nodes` 是最近 `visible` 个(按时间序),
/// `hidden` 是折叠进省略号的更早轮数。决策 7 = A + A1。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputNodeStrip {
    pub nodes: Vec<InputNode>,
    pub total: usize,
    pub hidden: usize,
}

/// content 首行、去空白、按字符截到 `max_chars`,做浮层摘要。
fn summarize(content: &str, max_chars: usize) -> String {
    let first = content
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    let trimmed = first.trim();
    let mut s: String = trimmed.chars().take(max_chars).collect();
    if trimmed.chars().count() > max_chars {
        s.push('…');
    }
    s
}

/// 抽出所有 role=User 的消息为节点,只保留最近 `max_visible` 个(默认 12),
/// 更早的折叠成 hidden 计数。Assistant / System / 工具 kind 都不算「一次输入」。
pub fn extract_input_nodes(messages: &[ChatMessage], max_visible: usize) -> InputNodeStrip {
    let all: Vec<InputNode> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == ChatRole::User)
        .map(|(i, m)| InputNode {
            message_index: i,
            summary: summarize(&m.content, 24),
            timestamp_ms: m.timestamp,
        })
        .collect();
    let total = all.len();
    let visible = max_visible.max(1);
    let hidden = total.saturating_sub(visible);
    let nodes = if hidden > 0 {
        all[total - visible..].to_vec()
    } else {
        all
    };
    InputNodeStrip {
        nodes,
        total,
        hidden,
    }
}

// ---- B17 / 决策 6:三级联动(agent → 项目/窗口 → 选窗口定项目 → 右区目录) ----

/// 右区「选定目录」的真实来源:当前会话的归属项目,派生而来、不是独立选择器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProject {
    pub path: String,
    pub name: String,
    /// 路径可用(存在且是目录);不可用走 Unknown project + Bind project 回退。
    pub usable: bool,
}

/// 从当前会话的 project 字段派生右区绑定。UI 接线时以 active session 的
/// source_project_path / source_project_name 调用;切 agent → 重选窗口 → 重新派生。
pub fn resolve_project_from_session(project_path: &str, project_name: &str) -> ResolvedProject {
    let usable = !project_path.is_empty() && Path::new(project_path).is_dir();
    ResolvedProject {
        path: project_path.to_string(),
        name: if project_name.is_empty() && usable {
            Path::new(project_path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            project_name.to_string()
        },
        usable,
    }
}

// ---- B17 / 决策 5:切目录时已打开文件按项目隔离保留 ----

/// 每个项目(选定目录)各自记住已打开的文件标签;切会话/项目只是换 key,
/// 不清空全局,切回来原样还原(符合 B11 按会话 key 记忆)。
#[derive(Debug, Default)]
pub struct OpenFilesByProject {
    by_project: HashMap<String, Vec<String>>,
}

impl OpenFilesByProject {
    pub fn new() -> Self {
        Self {
            by_project: HashMap::new(),
        }
    }

    /// 打开(或激活)一个文件:已存在则不动顺序,避免重复标签。
    pub fn open(&mut self, project: &str, path: &str) {
        let files = self.by_project.entry(project.to_string()).or_default();
        if !files.iter().any(|p| p == path) {
            files.push(path.to_string());
        }
    }

    pub fn files_for(&self, project: &str) -> &[String] {
        self.by_project
            .get(project)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn close(&mut self, project: &str, path: &str) {
        if let Some(files) = self.by_project.get_mut(project) {
            files.retain(|p| p != path);
        }
    }
}

// ---- 阶段 2b / B2b · 顶栏面包屑分组树(懒加载数据聚合,纯逻辑) ----

use hindsight_core::models::SessionMeta;

/// 分组树里的一行:一条历史会话。只留渲染要用的字段,`SessionMeta` 的拷贝。
#[derive(Debug, Clone)]
pub struct ChatTreeEntry {
    pub key: String,
    pub title: String,
    pub project_path: String,
    pub project_name: String,
}

impl From<&SessionMeta> for ChatTreeEntry {
    fn from(s: &SessionMeta) -> Self {
        Self {
            key: s.key.clone(),
            title: s.title.clone(),
            project_path: s.project_path.clone(),
            project_name: s.project_name.clone(),
        }
    }
}

/// 分组树里的一组:`starred` 为「☆ 已收藏」置顶分组(决策 18),其余按项目路径
/// 保序分组(首次出现的项目先列,决策 14)。`name` 是项目显示名,空则由渲染层
/// 显示「Unknown project」。
#[derive(Debug, Clone)]
pub struct ChatTreeGroup {
    pub path: String,
    pub name: String,
    pub starred: bool,
    pub entries: Vec<ChatTreeEntry>,
}

/// 把一次「点开面包屑」时查询到的全量会话聚成分组树:
/// 1) 先摘出 favorite 会话,作为唯一的置顶「☆ 已收藏」组(没有收藏会话则不出现);
/// 2) 其余按 project_path 保序分组(第一次出现的项目先列);
/// 3) 每组内按 updated_at 倒序(新会话在前)。
/// 纯函数、不依赖 gpui / store,便于「未打开不查询 / 分组正确 / 组内倒序」回归。
pub fn group_chat_tree(sessions: &[SessionMeta]) -> Vec<ChatTreeGroup> {
    // 组内倒序:先把全量按 updated_at 降序排好,再保序塞进各组,组内自然倒序。
    let mut ordered: Vec<&SessionMeta> = sessions.iter().collect();
    ordered.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));

    let mut groups: Vec<ChatTreeGroup> = Vec::new();

    // 1) 置顶收藏组(收藏会话同时仍会出现在自己项目组里,不互相排斥)
    let starred: Vec<ChatTreeEntry> = ordered
        .iter()
        .filter(|s| s.favorite)
        .map(|s| ChatTreeEntry::from(*s))
        .collect();
    if !starred.is_empty() {
        groups.push(ChatTreeGroup {
            path: "\u{2606}starred".to_string(), // 「☆ 已收藏」专用 key,不与项目路径撞
            name: String::new(),
            starred: true,
            entries: starred,
        });
    }

    // 2) 按项目路径保序分组(ordered 已是全局时间倒序,故每组内也是倒序)
    for s in &ordered {
        let path = s.project_path.clone();
        let name = s.project_name.clone();
        if let Some(g) = groups.iter_mut().find(|g| !g.starred && g.path == path) {
            g.entries.push(ChatTreeEntry::from(*s));
        } else {
            groups.push(ChatTreeGroup {
                path,
                name,
                starred: false,
                entries: vec![ChatTreeEntry::from(*s)],
            });
        }
    }

    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn msg(role: ChatRole, content: &str, ts: i64) -> ChatMessage {
        ChatMessage {
            role,
            content: content.to_string(),
            timestamp: ts,
            kind: Default::default(),
        }
    }

    #[test]
    fn diff_mode_has_no_dir_tree() {
        assert!(mode_meta(RightPanelMode::FileBrowser).has_dir_tree);
        assert!(!mode_meta(RightPanelMode::Diff).has_dir_tree);
        assert_eq!(
            mode_meta(RightPanelMode::Diff).view,
            RightView::SideBySideDiff
        );
        assert_eq!(RightPanelMode::default(), RightPanelMode::FileBrowser);
        assert_eq!(RightPanelMode::ALL.len(), 2);
    }

    #[test]
    fn ignore_target_git_node_modules() {
        assert!(should_ignore_dir("target"));
        assert!(should_ignore_dir("node_modules"));
        assert!(should_ignore_dir(".git"));
        assert!(!should_ignore_dir("src"));
    }

    #[test]
    fn list_dir_is_one_level_sorted_and_filtered() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("target")).unwrap();
        fs::create_dir(tmp.path().join("docs")).unwrap();
        fs::create_dir(tmp.path().join("src")).unwrap();
        fs::write(tmp.path().join("README.md"), "x").unwrap();
        fs::write(tmp.path().join("Cargo.toml"), "x").unwrap();
        fs::write(tmp.path().join(".hidden"), "x").unwrap();
        let entries = list_dir_on_demand(tmp.path());
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["docs", "src", "Cargo.toml", "README.md"]);
        assert_eq!(entries[0].kind, DirEntryKind::Dir);
        assert_eq!(entries[2].kind, DirEntryKind::File);
        assert!(list_dir_on_demand(Path::new("/no/such/path")).is_empty());
    }

    #[test]
    fn summarize_uses_first_nonempty_line_and_truncates() {
        assert_eq!(summarize("  \n B重构吧 \n 第二行", 24), "B重构吧");
        let s = summarize("这个会话的窗口是不是集成在聊天上面比较好呢", 8);
        assert!(s.chars().count() <= 9);
        assert!(s.ends_with('…'));
    }

    #[test]
    fn input_nodes_only_user_and_fold_over_12() {
        let mut msgs = Vec::new();
        for i in 0..15 {
            msgs.push(msg(ChatRole::User, &format!("第{}次输入", i), 1000 + i));
            msgs.push(msg(ChatRole::Assistant, "回答", 1000 + i));
        }
        let strip = extract_input_nodes(&msgs, 12);
        assert_eq!(strip.total, 15);
        assert_eq!(strip.hidden, 3);
        assert_eq!(strip.nodes.len(), 12);
        // 最近 12 个用户消息从下标 6 起(每轮 user 在偶数下标)
        assert_eq!(strip.nodes.first().unwrap().message_index, 6);
        assert_eq!(strip.nodes.last().unwrap().message_index, 28);
    }

    #[test]
    fn input_nodes_short_conversation_has_no_hidden() {
        let msgs = vec![
            msg(ChatRole::User, "B重构吧", 1924),
            msg(ChatRole::Assistant, "好", 1925),
            msg(ChatRole::User, "顶部功能栏应该是一横条吧", 1932),
        ];
        let strip = extract_input_nodes(&msgs, 12);
        assert_eq!(strip.total, 2);
        assert_eq!(strip.hidden, 0);
        assert_eq!(strip.nodes[1].summary, "顶部功能栏应该是一横条吧");
    }

    #[test]
    fn project_is_derived_from_session() {
        let tmp = tempfile::tempdir().unwrap();
        let p = resolve_project_from_session(&tmp.path().to_string_lossy(), "Hindsight");
        assert!(p.usable);
        assert_eq!(p.name, "Hindsight");
        let bad = resolve_project_from_session("/no/such/path", "");
        assert!(!bad.usable);
    }

    #[test]
    fn open_files_isolated_by_project() {
        let mut s = OpenFilesByProject::new();
        s.open("Hindsight", "chat.rs");
        s.open("Hindsight", "README.md");
        s.open("Hindsight", "chat.rs"); // 去重
        s.open("R6Game", "main.rs");
        assert_eq!(
            s.files_for("Hindsight").to_vec(),
            vec!["chat.rs".to_string(), "README.md".to_string()]
        );
        assert_eq!(
            s.files_for("R6Game").to_vec(),
            vec!["main.rs".to_string()]
        );
        assert!(s.files_for("Unknown").is_empty());
        s.close("Hindsight", "chat.rs");
        assert_eq!(s.files_for("Hindsight").to_vec(), vec!["README.md".to_string()]);
    }

    // ---- 阶段 2b · 面包屑分组树守卫 ----

    fn meta(
        key: &str,
        project_path: &str,
        project_name: &str,
        updated_at: i64,
        favorite: bool,
    ) -> SessionMeta {
        SessionMeta {
            key: key.to_string(),
            id: key.to_string(),
            host: String::new(),
            agent: hindsight_core::models::AgentId::Codex,
            title: key.to_string(),
            project_path: project_path.to_string(),
            project_name: project_name.to_string(),
            file_path: String::new(),
            created_at: updated_at,
            updated_at,
            message_count: 1,
            size_bytes: 1,
            git_branch: None,
            model: None,
            tokens_used: None,
            archived: false,
            source: None,
            spawned: false,
            favorite,
            pinned: false,
        }
    }

    #[test]
    fn chat_tree_empty_input_has_no_groups() {
        assert!(group_chat_tree(&[]).is_empty());
    }

    #[test]
    fn chat_tree_starred_group_is_first_and_exclusive() {
        let sessions = vec![
            meta("a", "/p/hindsight", "Hindsight", 300, false),
            meta("b", "/p/r6", "R6Game", 200, true),
            meta("c", "/p/hindsight", "Hindsight", 100, false),
        ];
        let groups = group_chat_tree(&sessions);
        // 第一组必须是「☆ 已收藏」,且只含收藏的那条
        assert!(groups[0].starred, "收藏组必须置顶");
        assert_eq!(groups[0].path, "\u{2606}starred");
        assert_eq!(groups[0].entries.len(), 1);
        assert_eq!(groups[0].entries[0].key, "b");
        // 收藏组后面不重复出现,且不再有第二个 starred 组
        assert_eq!(groups.iter().filter(|g| g.starred).count(), 1);
    }

    #[test]
    fn chat_tree_groups_by_project_in_first_seen_order_and_sorts_desc() {
        // 全局时间倒序 = r6-old(50) < hindsight-c(100) < r6-new(400) < hindsight-a(500)
        // 第一次出现的项目(按时间倒序遍历)决定组序:hindsight 先(a 最新)
        let sessions = vec![
            meta("old-h", "/p/h", "H", 10, false),
            meta("r6-new", "/p/r", "R", 400, false),
            meta("h-a", "/p/h", "H", 500, false),
            meta("h-c", "/p/h", "H", 100, false),
            meta("r-old", "/p/r", "R", 50, false),
        ];
        let groups = group_chat_tree(&sessions);
        assert_eq!(groups.len(), 2, "无收藏时应只有两个项目组");
        // 组序 = 项目首次出现顺序(全局倒序里 /p/h 的 h-a 最先)
        assert_eq!(groups[0].path, "/p/h");
        assert_eq!(groups[1].path, "/p/r");
        // 组内倒序
        assert_eq!(groups[0].entries[0].key, "h-a");
        assert_eq!(groups[0].entries[1].key, "h-c");
        assert_eq!(groups[0].entries[2].key, "old-h");
        assert_eq!(groups[1].entries[0].key, "r6-new");
        assert_eq!(groups[1].entries[1].key, "r-old");
        // 每组计数正确
        assert_eq!(groups[0].entries.len(), 3);
        assert_eq!(groups[1].entries.len(), 2);
    }

    #[test]
    fn chat_tree_starred_session_also_stays_in_its_project_group() {
        let sessions = vec![
            meta("fav", "/p/h", "H", 500, true),
            meta("plain", "/p/h", "H", 100, false),
        ];
        let groups = group_chat_tree(&sessions);
        assert!(groups[0].starred);
        let project_group = groups.iter().find(|g| !g.starred).unwrap();
        assert_eq!(project_group.entries.len(), 2, "收藏会话仍应在自己项目组里");
        assert_eq!(project_group.entries[0].key, "fav");
        // 项目名为空时保留空串,由渲染层显示「Unknown project」
        let empty = vec![meta("x", "", "", 1, false)];
        assert_eq!(group_chat_tree(&empty)[0].name, "");
    }
}
