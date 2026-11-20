// B 方案 v2 右区常驻功能区的数据 / 状态层(六模式注册表、按会话状态、
// 目录树按需展开、输入节点条、分组树聚合)。纯逻辑、不依赖 gpui,可确定性
// 单测;阶段 3–8 已完成 GPUI 渲染接线,阶段 9 删除过渡 allow(dead_code)。

use std::collections::{HashMap, HashSet};
use std::path::Path;

use hindsight_core::chat::{ChatMessage, ChatRole};

// ---- B19 / 决策 3、15、17:右区模式注册表(六模式,两组纯文字切换) ----

/// 右栏头左段的两组(决策 17):工作区「文件 差异」│ 资料库「记忆 技能 洞察 清理」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeGroup {
    Workspace,
    Library,
}

/// 右功能区当前显示哪一种视图,注册表见 `mode_meta`。
/// v2:工作区 Files / Diff + 资料库 Memory / Skills / Insights / Cleanup 共六项。
/// 加新模式 = 加一个变体 + 一个 `mode_meta` 分支(注册表驱动)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RightPanelMode {
    /// 启动默认(决策 20)
    #[default]
    Files,
    Diff,
    Memory,
    Skills,
    Insights,
    Cleanup,
}

impl RightPanelMode {
    /// `ALL` 供栏头左段遍历生成纯文字项;顺序 = 栏头从左到右(工作区在前)。
    pub const ALL: [Self; 6] = [
        Self::Files,
        Self::Diff,
        Self::Memory,
        Self::Skills,
        Self::Insights,
        Self::Cleanup,
    ];

    // 注册表 API 完整性保留(B19):group()/label() 供后续加模式/文档使用,
    // 当前渲染走 meta.group 字段与 label_key(),故精准放行 dead_code。
    #[allow(dead_code)]
    pub fn group(self) -> ModeGroup {
        match self {
            Self::Files | Self::Diff => ModeGroup::Workspace,
            Self::Memory | Self::Skills | Self::Insights | Self::Cleanup => ModeGroup::Library,
        }
    }

    /// UI 层再过 i18n;这里保持纯数据,不耦合 crate::i18n。
    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Files => "File browser",
            Self::Diff => "Diff",
            Self::Memory => "Memory",
            Self::Skills => "Skills",
            Self::Insights => "Insights",
            Self::Cleanup => "Clean up",
        }
    }

    /// 右栏头纯文字项的 i18n key(阶段 3 接线)。与 locales/zh-Hans.json
    /// 中已有词条对齐,label() 保留作英文回退/文档用。
    pub fn label_key(self) -> &'static str {
        match self {
            Self::Files => "Files",
            Self::Diff => "Diff",
            Self::Memory => "Memory",
            Self::Skills => "Skills",
            Self::Insights => "Insights",
            Self::Cleanup => "Clean up",
        }
    }
}

/// 栏头右段该摆哪组操作。资料库模式各有自己的筛选/操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightOps {
    FileBrowser,
    Diff,
    Memory,
    Skills,
    Insights,
    Cleanup,
}

/// 主体视图形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightView {
    /// 文件浏览:目录树 + 只读预览
    TreeAndPreview,
    /// 差异:占满并排 diff
    SideBySideDiff,
    /// 记忆 / 技能:列表 ≈240 + 阅读面 ≈468
    ListAndReader,
    /// 洞察:看板卡片按宽度换行
    Dashboard,
    /// 清理:候选列表 + 栏头批量操作
    CleanupList,
}

/// 注册表项元数据,对应文档「{标题, 分组, 栏头右段操作, 主体视图, 是否带树, 状态记忆 key}」。
/// 阶段 9:部分字段(right_ops/view/has_dir_tree/title)供后续栏头/主体接线保留,
/// 精准放行 dead_code。
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct ModeMeta {
    pub title: &'static str,
    pub group: ModeGroup,
    pub right_ops: RightOps,
    pub view: RightView,
    pub has_dir_tree: bool,
    pub state_key: &'static str,
}

pub fn mode_meta(mode: RightPanelMode) -> ModeMeta {
    match mode {
        RightPanelMode::Files => ModeMeta {
            title: "File browser",
            group: ModeGroup::Workspace,
            right_ops: RightOps::FileBrowser,
            view: RightView::TreeAndPreview,
            has_dir_tree: true,
            state_key: "right_panel:files",
        },
        RightPanelMode::Diff => ModeMeta {
            title: "Diff",
            group: ModeGroup::Workspace,
            right_ops: RightOps::Diff,
            view: RightView::SideBySideDiff,
            has_dir_tree: false,
            state_key: "right_panel:diff",
        },
        RightPanelMode::Memory => ModeMeta {
            title: "Memory",
            group: ModeGroup::Library,
            right_ops: RightOps::Memory,
            view: RightView::ListAndReader,
            has_dir_tree: false,
            state_key: "right_panel:memory",
        },
        RightPanelMode::Skills => ModeMeta {
            title: "Skills",
            group: ModeGroup::Library,
            right_ops: RightOps::Skills,
            view: RightView::ListAndReader,
            has_dir_tree: false,
            state_key: "right_panel:skills",
        },
        RightPanelMode::Insights => ModeMeta {
            title: "Insights",
            group: ModeGroup::Library,
            right_ops: RightOps::Insights,
            view: RightView::Dashboard,
            has_dir_tree: false,
            state_key: "right_panel:insights",
        },
        RightPanelMode::Cleanup => ModeMeta {
            title: "Clean up",
            group: ModeGroup::Library,
            right_ops: RightOps::Cleanup,
            view: RightView::CleanupList,
            has_dir_tree: false,
            state_key: "right_panel:cleanup",
        },
    }
}

// ---- B11 / 决策 19:按会话记忆右区状态(模式、收起、筛选) ----

/// 每个会话各自记住的右区状态(决策 19:模式 / 收起 / 记忆·技能筛选都随会话)。
/// 新会话或没记录过时用 `Default`:模式 Files、展开、筛选空(渲染层默认取该会话项目)。
/// 文件浏览的打开文件仍按项目隔离(见 `OpenFilesByProject`),不进这里。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RightSessionState {
    pub mode: RightPanelMode,
    pub collapsed: bool,
    /// 记忆模式栏头筛选(原记忆页侧栏导航),空 = 由渲染层默认该会话项目。
    pub memory_filter: String,
    /// 技能模式栏头筛选(原技能页侧栏导航),空 = 默认。
    pub skills_filter: String,
}

impl Default for RightSessionState {
    fn default() -> Self {
        Self {
            mode: RightPanelMode::Files,
            collapsed: false,
            memory_filter: String::new(),
            skills_filter: String::new(),
        }
    }
}

/// 按会话(source_key)存取右区状态;只存打开过的会话,关闭会话时 `remove`。
#[derive(Debug, Default)]
pub struct RightStateBySession {
    by_session: std::collections::HashMap<String, RightSessionState>,
}

/// 按会话(source_key)存取右区状态;只存打开过的会话,关闭会话时 `remove`。
#[allow(dead_code)]
impl RightStateBySession {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &str) -> RightSessionState {
        self.by_session.get(key).cloned().unwrap_or_default()
    }

    /// 写回某会话的右区状态(切模式 / 折叠 / 筛选时调用)。
    pub fn set(&mut self, key: &str, state: RightSessionState) {
        self.by_session.insert(key.to_string(), state);
    }

    /// 只改模式,其余字段保留(最常用的切模式路径)。
    pub fn set_mode(&mut self, key: &str, mode: RightPanelMode) {
        let mut s = self.get(key);
        s.mode = mode;
        self.set(key, s);
    }

    /// 只改收起态,其余字段保留。
    pub fn set_collapsed(&mut self, key: &str, collapsed: bool) {
        let mut s = self.get(key);
        s.collapsed = collapsed;
        self.set(key, s);
    }

    pub fn remove(&mut self, key: &str) {
        self.by_session.remove(key);
    }

    pub fn len(&self) -> usize {
        self.by_session.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_session.is_empty()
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

#[allow(dead_code)]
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

// ---- 阶段 4 / B15、B16、决策 4、5:右区文件浏览状态(纯逻辑,可单测) ----

/// 文件浏览模式的状态:展开过的目录(按「项目::相对目录」记,展开才读一次)、
/// 目录内容缓存、按项目隔离的已打开文件标签、当前查看的文件。
#[derive(Debug, Default)]
pub struct RightFilesState {
    expanded_dirs: HashSet<String>,
    dir_cache: HashMap<String, Vec<DirEntry>>,
    open_files: OpenFilesByProject,
    active_file: Option<String>,
}

impl RightFilesState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 目录是否已展开。key = 项目路径 + "::" + 相对目录。
    pub fn is_expanded(&self, project: &str, rel: &str) -> bool {
        self.expanded_dirs.contains(&Self::dir_key(project, rel))
    }

    /// 展开 / 收起目录;首次展开时调用 `list_dir_on_demand` 读一次并缓存。
    pub fn toggle_dir(&mut self, project: &str, rel: &str, abs: &Path) {
        let key = Self::dir_key(project, rel);
        if self.expanded_dirs.remove(&key) {
            return; // 收起
        }
        self.expanded_dirs.insert(key.clone());
        if !self.dir_cache.contains_key(&key) {
            self.dir_cache
                .insert(key, list_dir_on_demand(abs));
        }
    }

    /// 已缓存的目录内容(未展开或未读则返回空)。
    pub fn cached(&self, project: &str, rel: &str) -> &[DirEntry] {
        self.dir_cache
            .get(&Self::dir_key(project, rel))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn open_file(&mut self, project: &str, path: &str) {
        self.open_files.open(project, path);
        self.active_file = Some(path.to_string());
    }

    pub fn close_file(&mut self, project: &str, path: &str) {
        self.open_files.close(project, path);
        if self.active_file.as_deref() == Some(path) {
            self.active_file = self.open_files.files_for(project).last().cloned();
        }
    }

    pub fn files_for(&self, project: &str) -> &[String] {
        self.open_files.files_for(project)
    }

    pub fn active_file(&self) -> Option<&str> {
        self.active_file.as_deref()
    }

    pub fn set_active(&mut self, path: &str) {
        self.active_file = Some(path.to_string());
    }

    fn dir_key(project: &str, rel: &str) -> String {
        format!("{}::{}", project, rel)
    }
}

// ---- 阶段 2b / B2b · 顶栏面包屑分组树(懒加载数据聚合,纯逻辑) ----

use hindsight_core::models::SessionMeta;

/// 分组树里的一行:一条历史会话。只留渲染要用的字段,`SessionMeta` 的拷贝。
#[allow(dead_code)]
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

/// 把一次「点开面包屑」时查询到的全量会话聚成分组树:先摘出 favorite 会话
/// 作为唯一的置顶「☆ 已收藏」组(没有收藏会话则不出现);其余按 project_path
/// 保序分组(第一次出现的项目先列);每组内按 updated_at 倒序(新会话在前)。
/// 纯函数、不依赖 gpui / store,便于「未打开不查询 / 分组正确 / 组内倒序」回归。
pub fn group_chat_tree(sessions: &[SessionMeta]) -> Vec<ChatTreeGroup> {
    // 组内倒序:先把全量按 updated_at 降序排好,再保序塞进各组,组内自然倒序。
    let mut ordered: Vec<&SessionMeta> = sessions.iter().collect();
    ordered.sort_by_key(|s| std::cmp::Reverse(s.updated_at));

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
        assert!(mode_meta(RightPanelMode::Files).has_dir_tree);
        assert!(!mode_meta(RightPanelMode::Diff).has_dir_tree);
        assert_eq!(
            mode_meta(RightPanelMode::Diff).view,
            RightView::SideBySideDiff
        );
        assert_eq!(RightPanelMode::default(), RightPanelMode::Files);
        assert_eq!(RightPanelMode::ALL.len(), 6);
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

    // ---- 阶段 3 · 模式注册表 + 按会话状态 守卫 ----

    #[test]
    fn six_modes_split_into_two_groups_and_registry_is_complete() {
        assert_eq!(RightPanelMode::ALL.len(), 6);
        // 工作区 2 + 资料库 4
        let ws = RightPanelMode::ALL
            .iter()
            .filter(|m| m.group() == ModeGroup::Workspace)
            .count();
        let lib = RightPanelMode::ALL
            .iter()
            .filter(|m| m.group() == ModeGroup::Library)
            .count();
        assert_eq!(ws, 2);
        assert_eq!(lib, 4);
        // 每个模式都有注册表项,标题/分组一致,状态 key 唯一
        let mut keys = std::collections::HashSet::new();
        for m in RightPanelMode::ALL {
            let meta = mode_meta(m);
            assert!(!meta.title.is_empty());
            assert_eq!(meta.group, m.group());
            assert!(
                keys.insert(meta.state_key),
                "state_key 重复: {}",
                meta.state_key
            );
            assert_eq!(meta.title, m.label());
        }
        // 只有文件浏览带目录树;差异并排;记忆/技能列表+阅读;洞察看板;清理列表
        assert!(mode_meta(RightPanelMode::Files).has_dir_tree);
        assert_eq!(
            mode_meta(RightPanelMode::Memory).view,
            RightView::ListAndReader
        );
        assert_eq!(
            mode_meta(RightPanelMode::Skills).view,
            RightView::ListAndReader
        );
        assert_eq!(
            mode_meta(RightPanelMode::Insights).view,
            RightView::Dashboard
        );
        assert_eq!(
            mode_meta(RightPanelMode::Cleanup).view,
            RightView::CleanupList
        );
        assert_eq!(RightPanelMode::default(), RightPanelMode::Files);
    }

    #[test]
    fn right_state_is_remembered_per_session() {
        let mut by = RightStateBySession::new();
        // 未记录的会话 = 默认 Files + 展开 + 空筛选(决策 20 默认模式)
        let d = by.get("new-session");
        assert_eq!(d.mode, RightPanelMode::Files);
        assert!(!d.collapsed);
        assert!(d.memory_filter.is_empty());
        // 会话 1:记忆模式 + 收起 + 筛选 R6Game
        by.set_mode("s1", RightPanelMode::Memory);
        by.set_collapsed("s1", true);
        by.set(
            "s1",
            RightSessionState {
                memory_filter: "R6Game".into(),
                ..by.get("s1")
            },
        );
        // 会话 2:差异模式(不影响会话 1)
        by.set_mode("s2", RightPanelMode::Diff);
        assert_eq!(by.get("s1").mode, RightPanelMode::Memory);
        assert!(by.get("s1").collapsed);
        assert_eq!(by.get("s1").memory_filter, "R6Game");
        assert_eq!(by.get("s2").mode, RightPanelMode::Diff);
        assert!(!by.get("s2").collapsed, "会话 2 应仍是默认展开");
        // set_mode 保留同会话的其他字段
        by.set_mode("s1", RightPanelMode::Skills);
        assert!(by.get("s1").collapsed, "切模式不应重置收起态");
        assert_eq!(by.get("s1").memory_filter, "R6Game", "切模式不应清筛选");
        assert_eq!(by.len(), 2);
        // 关闭会话清理,回退默认
        by.remove("s1");
        assert_eq!(by.get("s1").mode, RightPanelMode::Files);
        assert_eq!(by.len(), 1);
    }

    #[test]
    fn right_files_state_caches_dirs_and_isolates_open_files() {
        // 展开只读一次:用一个临时目录,两次 toggle(展→收→展)不应重读。
        let tmp = std::env::temp_dir().join("hindsight_right_files_probe");
        let _ = std::fs::create_dir_all(&tmp);
        let _ = std::fs::write(tmp.join("a.txt"), b"a");
        let sub = tmp.join("sub");
        let _ = std::fs::create_dir_all(&sub);
        let _ = std::fs::write(sub.join("b.rs"), b"b");
        let mut s = RightFilesState::new();
        assert!(!s.is_expanded("p", ""));
        s.toggle_dir("p", "", &tmp);
        assert!(s.is_expanded("p", ""));
        let first = s.cached("p", "").to_vec();
        assert_eq!(first.len(), 2, "根目录应含一个文件 + 一个子目录");
        // 忽略目录不出现(.git / target 之类),这里没有,但根节点应为 Dir/File 两类
        assert!(first.iter().any(|e| e.name == "a.txt"));
        s.toggle_dir("p", "", &tmp); // 收起
        assert!(!s.is_expanded("p", ""));
        s.toggle_dir("p", "", &tmp); // 再展开:命中缓存
        assert_eq!(s.cached("p", "").len(), 2, "再展开须命中缓存、不重读");

        // 已打开文件按项目隔离
        s.open_file("p1", "x.rs");
        s.open_file("p1", "y.rs");
        s.open_file("p2", "z.rs");
        assert_eq!(s.files_for("p1"), &["x.rs".to_string(), "y.rs".to_string()]);
        assert_eq!(s.files_for("p2"), &["z.rs".to_string()]);
        assert_eq!(s.active_file(), Some("z.rs"));
        // 关闭非活跃文件不影响当前活跃
        s.close_file("p1", "y.rs");
        assert_eq!(s.active_file(), Some("z.rs"), "关闭非活跃文件不应改 active");
        assert_eq!(s.files_for("p1"), &["x.rs".to_string()]);
        // 关闭当前活跃文件后回退(p2 已无文件 → None)
        s.close_file("p2", "z.rs");
        assert_eq!(s.active_file(), None, "关闭当前文件后 p2 无文件则回退到 None");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
