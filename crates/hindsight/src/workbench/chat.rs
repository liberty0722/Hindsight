//! 聊天窗口整页(`Page::Chat`):和左侧选中的 agent 关联,可选不同 LLM 对话。
//!
//! 布局:顶部工具条(Agent/模型下拉 + 设置 + 清空)/ 多会话标签栏 / 消息流 /
//! 底部输入行。连接设置里可编辑自定义 endpoint/model/key(持久化到 prefs),
//! 预设 + 覆盖的解析、会话集合状态机都是 `hindsight_core::chat` 纯函数,可单测。
//! 发请求时把 `reqwest::blocking` 放进独立系统线程(不能进 GPUI 异步 executor),
//! 用 oneshot 把结果送回 UI executor,按 session_id + generation 归档,丢弃过期回复。

use super::*;
use crate::ui::open_closable_dialog;
use futures::channel::oneshot;
use futures::StreamExt;
use gpui::prelude::FluentBuilder as _;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::PopupMenuItem;
use gpui_component::popover::Popover;
use gpui_component::text::TextView;
use hindsight_core::chat::{
    self, ChatMessage, ChatMessageKind, ChatRole, CliEvent, ModelPreset, SendAction,
    SessionSet,
};
use hindsight_core::models::{AgentId, TranscriptMessage};

/// Workbench 构造时一并建好的输入框(消息 + 连接覆盖三格 + 添加模型表单四格)。
pub(super) struct ChatInputs {
    pub(super) message: Entity<InputState>,
    pub(super) url: Entity<InputState>,
    pub(super) model: Entity<InputState>,
    pub(super) key: Entity<InputState>,
    pub(super) new_label: Entity<InputState>,
    pub(super) new_id: Entity<InputState>,
    pub(super) new_url: Entity<InputState>,
    pub(super) new_key: Entity<InputState>,
}

const CONN_PREF: &str = "chat_connection.json";
const SESSIONS_PREF: &str = "chat_sessions.json";
const MODELS_PREF: &str = "chat_models.json";
/// 阶段 14:按会话记住消息流滚动位置与轮次游标。ListState 进程内常驻(切会话
/// 不丢滚动态),需持久化的是进程重启这一跳;独立文件,不动 SessionSet 序列化契约。
const SCROLL_PREF: &str = "chat_scroll.json";

/// 单个会话记住的位置。`item_ix == 该会话消息数` 表示「在末尾 / follow-tail」,
/// 恢复成 gpui::ListOffset{item_ix: count} 即回到最新;小于它则是中间某轮。
/// `offset_in_item` 是 Pixels 的 f32 值(Pixels.0 不外露,用 as_f32/px 转换)。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct SavedScroll {
    item_ix: usize,
    offset_in_item: f32,
    nav_cursor: usize,
}

/// 按会话 id 记的一份滚动快照。用 HashMap 而非 Vec:会话可增删,id 稳定。
type ScrollMemo = std::collections::HashMap<u64, SavedScroll>;

fn load_scroll_memo() -> ScrollMemo {
    crate::prefs::read(SCROLL_PREF)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_scroll_memo(memo: &ScrollMemo) {
    if let Ok(bytes) = serde_json::to_vec(memo) {
        let _ = crate::prefs::write(SCROLL_PREF, &bytes);
    }
}

/// 阶段 14:无记录时的默认轮次游标 = 最新一轮(total-1);空会话回落到 0。
/// 抽成纯函数便于确定性单测「默认最新」语义。
fn nav_at_latest(total: usize) -> usize {
    total.saturating_sub(1)
}

/// 面包屑分组树:每个项目组默认只展示的会话条数,超出的折叠到「展开更多 (N)」。
/// 与图 1g 参考一致——每组 5 条,多于 5 条给展开更多,避免弹出层里一个项目刷屏。
const TREE_GROUP_PAGE: usize = 5;
/// 分组树弹出层最大高度(随界面缩放)。旧值 420 偏矮、看会话要翻很久(用户 2026-11-20)。
const TREE_POPOVER_H: Zpx = Zpx(560.);

/// 持久化的模型库:用户自定义档位 + 网关 `/v1/models` 刷新得到的档位 +
/// 是否启用「自动发现本机 agent CLI 模型」。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct ModelLibrary {
    pub(super) custom: Vec<ModelPreset>,
    pub(super) gateway: Vec<ModelPreset>,
    #[serde(default = "default_auto_discover")]
    pub(super) auto_discover: bool,
}

fn default_auto_discover() -> bool {
    true
}

fn load_library() -> ModelLibrary {
    crate::prefs::read(MODELS_PREF)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| ModelLibrary {
            auto_discover: true,
            ..Default::default()
        })
}

fn save_library(lib: &ModelLibrary) {
    if let Ok(bytes) = serde_json::to_vec(lib) {
        let _ = crate::prefs::write(MODELS_PREF, &bytes);
    }
}

/// 启动时从 prefs 读回自定义连接配置(不存在/损坏 = 全空,回落内置预设)。
/// 落盘文件若被手改成非法地址,该字段作废,避免把 key 发给畸形目标。
pub(super) fn load_connection() -> chat::ConnectionOverride {
    let mut ov: chat::ConnectionOverride = crate::prefs::read(CONN_PREF)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if !ov.base_url.is_empty() && chat::validate_base_url(&ov.base_url).is_err() {
        ov.base_url.clear();
    }
    ov
}

fn save_connection(ov: &chat::ConnectionOverride) {
    if let Ok(bytes) = serde_json::to_vec(ov) {
        let _ = crate::prefs::write(CONN_PREF, &bytes);
    }
}

/// 读回持久化的多会话集合(损坏/不存在 = None,调用方回落到全新集合)。
fn load_set() -> Option<SessionSet> {
    crate::prefs::read(SESSIONS_PREF).and_then(|s| serde_json::from_str(&s).ok())
}

/// 原子落盘会话集合(标签、消息、草稿、agent、模型、active)。
fn save_set(set: &SessionSet) {
    if let Ok(bytes) = serde_json::to_vec(set) {
        let _ = crate::prefs::write(SESSIONS_PREF, &bytes);
    }
}

/// URL 校验错误 -> 本地化文案(稳定 key,避免把内部错误枚举暴露到 UI)。
fn base_url_error_message(err: chat::BaseUrlError) -> String {
    let key = match err {
        chat::BaseUrlError::Parse => "Invalid endpoint URL.",
        chat::BaseUrlError::UnsupportedScheme => "Use http or https for the endpoint.",
        chat::BaseUrlError::MissingHost => "Endpoint is missing a host.",
        // Empty 由 decide_send 的 Unconfigured 分支处理,这里不会走到,给兜底即可
        chat::BaseUrlError::Empty => "Invalid endpoint URL.",
    };
    t(key).to_string()
}

/// 聊天页状态:多会话真相在 `set`(可持久化),这里只补 GPUI 运行时(滚动条、输入框、生效配置)。
pub(super) struct ChatState {
    pub(super) inputs: ChatInputs,
    /// 所有会话(id/title/messages/agent/model/draft/sending/generation/error)
    pub(super) set: SessionSet,
    /// 阶段 2(消息流虚拟化):与 set.sessions 同序的虚拟化列表状态。
    /// gpui::list 只测可见行、只绘可见气泡,长会话不再每帧全量重建。
    /// ListState 内部 Rc<RefCell>,clone 给列表元素共享;每会话独立保证切会话
    /// 不复用彼此的滚动态/测量缓存。
    lists: Vec<gpui::ListState>,
    /// 实际下拉列表 = 内置 + 自动发现(agent CLI) + 网关刷新 + 用户自定义(去重)
    models: Vec<ModelPreset>,
    /// 启动时自动发现的模型档位(CLI 列表或 HTTP 降级结果),缓存起来,
    /// 增删模型/重建下拉时复用,避免每次都联网/跑 CLI。
    discovered: Vec<ModelPreset>,
    /// 发现结果是否来自 CodeBuddy CLI 的 /model 列表。true 时下拉为
    /// 「接入内网 + 本地(自定义)」两组,不再塞 7 个公网硬编码预设。
    cli_ok: bool,
    /// 是否允许 CLI 会话执行工具(Bash/Read 等)并把命令/输出实时显示到聊天窗口。
    /// 默认 false(纯对话,无副作用);开启后等于 codebuddy -y,会真实执行工具。
    pub(super) allow_cli_tools: bool,
    /// 持久化的模型库(自定义 / 网关 / 自动发现开关)
    pub(super) library: ModelLibrary,
    /// 网关刷新进行中(禁用按钮)
    pub(super) refreshing_models: bool,
    settings_open: bool,
    /// 已生效的自定义连接覆盖(点「保存」才更新,并持久化)
    connection: chat::ConnectionOverride,
    /// 连接设置面板内的校验错误/提示(与消息流里的运行错误分开)
    connection_error: Option<String>,
    /// 阶段 2b 面包屑分组树:点开时才从 store 查该 agent 全部会话(不受 12 条上限)
    tree_sessions: Vec<SessionMeta>,
    /// 分组树正在后台查询(加载中占位)
    tree_loading: bool,
    /// 上次查询对应的 agent;切 agent 后需重新懒加载(决策 1 联动)
    tree_agent: Option<AgentId>,
    /// 面包屑分组树里已点「展开更多」的项目组(按 project_path 记)。
    /// 缺省=只列前 TREE_GROUP_PAGE(5) 条;点开后该组显示全量。
    tree_expanded_groups: HashSet<String>,
    /// L4:底部输入导航胶囊当前选中的「第几轮用户输入」(下标,0-based)。
    /// 点 ↑/↓ 或浮层节点时更新,并滚到对应消息;切会话时由 min(total-1) 夹取。
    pub(super) input_nav_cursor: usize,
    /// 阶段 14:按会话记住滚动位置与轮次游标,进程重启后 restore_scrolls 恢复。
    /// 「离开当前会话」(切/新建/跳转/一键到底)时 capture_active_scroll 更新并写盘。
    scroll_memo: ScrollMemo,
}

/// 发现下拉模型:优先用 CodeBuddy CLI 的 /model 列表(分「接入内网官方 /
/// 本地自定义」两组,自带内网登录态);CLI 不可用/未装时降级到旧的
/// `models.json` + 本地网关 HTTP 发现,保证离线也能用。
fn discover_models() -> (Vec<ModelPreset>, bool) {
    match chat::fetch_cli_models() {
        Ok(models) if !models.is_empty() => (models, true),
        _ => (chat::discover_agent_cli_models(), false),
    }
}

/// 组装下拉列表。cli_ok=true 时下拉只有两组:接入内网官方 / 本地(自定义),
/// 不再有单独的「自定义连接」组和 Custom 占位档;用户自己新增的自定义模型
/// (library.custom / gateway)也归入「本地(自定义)」组,统一管理。
/// cli_ok=false(CLI 不可用降级)时保留完整 builtin 预设。
fn assemble_models(
    discovered: &[ModelPreset],
    cli_ok: bool,
    library: &ModelLibrary,
) -> Vec<ModelPreset> {
    let builtins: Vec<ModelPreset> = chat::builtin_models()
        .into_iter()
        .filter(|_| !cli_ok) // cli_ok 时不塞任何公网硬编码预设(含 Custom 占位)
        .map(|mut m| {
            m.group = "builtin".into();
            m
        })
        .collect();
    let mut rest: Vec<ModelPreset> = [library.gateway.clone(), library.custom.clone()].concat();
    for m in &mut rest {
        // 用户自定义 / 网关模型一律归到「本地(自定义)」组
        m.group = "custom".into();
    }
    chat::merge_models(&builtins, discovered, &rest)
}

impl ChatState {
    pub(super) fn new(
        inputs: ChatInputs,
        initial: chat::ConnectionOverride,
        sidebar_agent: Option<AgentId>,
    ) -> Self {
        let agent = chat::linked_agent(sidebar_agent, AgentId::ClaudeCode);
        let library = load_library();
        let (discovered, cli_ok) = if library.auto_discover {
            discover_models()
        } else {
            (Vec::new(), false)
        };
        let models = assemble_models(&discovered, cli_ok, &library);
        let default_ix = chat::default_model_ix(&models);
        // 恢复会话集合并修正不变量(防 sending 残留卡死、active/越界脏数据)
        let mut set = load_set().unwrap_or_else(|| SessionSet::new(agent, default_ix));
        set.sanitize(models.len());
        // 虚拟化列表:与会话同序,每会话一个;初值 item_count = 该会话消息数,
        // 运行期由 render_chat_messages 对账 splice 保持同步(阶段 2)。
        let lists = set
            .sessions
            .iter()
            .map(|s| {
                gpui::ListState::new(
                    s.messages.len(),
                    gpui::ListAlignment::Bottom,
                    zpx(512.),
                )
            })
            .collect();
        // 阶段 14:读回按会话记住的滚动位置。无记录的会话不 scroll_to,
        // 保持 ListAlignment::Bottom 的天然末尾(默认最新);有记录的按锚点恢复。
        let scroll_memo = load_scroll_memo();
        // 当前激活会话的轮次游标:有记录用记录值,无记录默认落在最新一轮
        // (total-1),修掉旧版恒为 0 导致「重进显示第 1 轮」的割裂。
        let active_nav = scroll_memo
            .get(&set.active_id)
            .map(|s| s.nav_cursor)
            .unwrap_or_else(|| {
                nav_at_latest(right_panel::extract_input_nodes(&set.active().messages, usize::MAX).total)
            });
        let state = Self {
            inputs,
            set,
            lists,
            models,
            discovered,
            cli_ok,
            library,
            allow_cli_tools: false,
            refreshing_models: false,
            settings_open: false,
            connection: initial,
            connection_error: None,
            tree_sessions: Vec::new(),
            tree_loading: false,
            tree_agent: None,
            tree_expanded_groups: HashSet::new(),
            input_nav_cursor: active_nav,
            scroll_memo,
        };
        state.restore_scrolls();
        state
    }

    /// 阶段 14:启动恢复。对每个有记录的会话按其滚动锚点 scroll_to;末尾记录
    /// (item_ix==消息数)恢复成 gpui::ListOffset{item_ix:count} 保持 follow-tail。
    /// 记录越界(会话消息被清空/删过)时 scroll_to 会夹到 count,不会 panic。
    fn restore_scrolls(&self) {
        for (i, s) in self.set.sessions.iter().enumerate() {
            let Some(saved) = self.scroll_memo.get(&s.id) else {
                continue;
            };
            let list = &self.lists[i.min(self.lists.len().saturating_sub(1))];
            list.scroll_to(gpui::ListOffset {
                item_ix: saved.item_ix,
                offset_in_item: px(saved.offset_in_item),
            });
        }
    }

    /// 阶段 14:离开当前会话 / 主动跳转前,读 ListState 当前滚动锚点记进 memo
    /// 并写盘。Bottom 对齐在末尾时 logical_scroll_top() 返回 item_ix=count,
    /// 正好作为「在最新」的持久标记。供 Workbench::flush_chat_scroll 在退出兜底调用。
    pub(super) fn capture_active_scroll(&mut self) {
        let id = self.set.active_id;
        let top = self.active_list().logical_scroll_top();
        self.scroll_memo.insert(
            id,
            SavedScroll {
                item_ix: top.item_ix,
                offset_in_item: top.offset_in_item.as_f32(),
                nav_cursor: self.input_nav_cursor,
            },
        );
        save_scroll_memo(&self.scroll_memo);
    }

    /// 阶段 14:一键回到最新。消息流滚到末尾(item_ix=消息数,follow-tail),
    /// 轮次游标置最新一轮,并把「在末尾」记进 memo。无 cx:notify 由调用方做。
    fn jump_to_latest(&mut self) {
        let total = right_panel::extract_input_nodes(&self.set.active().messages, usize::MAX)
            .total;
        self.input_nav_cursor = nav_at_latest(total);
        let count = self.active_list().item_count();
        self.active_list().scroll_to(gpui::ListOffset {
            item_ix: count,
            offset_in_item: px(0.),
        });
        self.capture_active_scroll();
    }

    /// 阶段 14:切到目标会话后,把全局轮次游标设为该会话记住的值;无记录则
    /// 落到最新一轮。配合 restore_scrolls 完成「回来恢复 / 默认最新」。
    fn apply_session_nav(&mut self) {
        self.input_nav_cursor = self
            .scroll_memo
            .get(&self.set.active_id)
            .map(|s| s.nav_cursor)
            .unwrap_or_else(|| {
                nav_at_latest(right_panel::extract_input_nodes(&self.set.active().messages, usize::MAX).total)
            });
    }

    /// 重建下拉列表。删档位后必须同步重索引所有会话的 model_ix,否则会指向
    /// 错误的模型。`old_len` 用于判断是否需要把越界的 ix 收敛。
    fn rebuild_models(&mut self, cx: &mut Context<Workbench>) {
        // 复用启动时缓存的自动发现结果,避免每次增删/开关都联网拉目录。
        let discovered: Vec<ModelPreset> = if self.library.auto_discover {
            self.discovered.clone()
        } else {
            Vec::new()
        };
        self.models = assemble_models(&discovered, self.cli_ok, &self.library);
        // 只收敛越界的 model_ix,不碰 sending/error:用户可能在发送途中增删模型,
        // 此时不能像启动时那样用 sanitize 清掉在途状态。
        for s in &mut self.set.sessions {
            if s.model_ix >= self.models.len() {
                s.model_ix = 0;
            }
        }
        save_library(&self.library);
        self.persist();
        cx.notify();
    }

    /// 把会话集合落盘(GUI 各处变更后调用)。
    pub(super) fn persist(&self) {
        save_set(&self.set);
    }

    /// 进入页时,左侧选中的 agent 仅作为「全新空会话」的默认 agent;
    /// 不覆盖已恢复/进行中的会话选择,避免每次进页都丢掉用户的 per-session 设定。
    pub(super) fn sync_sidebar(&mut self, sidebar_agent: Option<AgentId>) {
        if let Some(a) = sidebar_agent {
            if self.set.active().messages.is_empty() && self.set.active().draft.is_empty() {
                self.set.active_mut().agent = a;
                self.persist();
            }
        }
    }

    fn preset(&self) -> &ModelPreset {
        let ix = self.set.active().model_ix;
        &self.models[ix.min(self.models.len() - 1)]
    }

    /// 阶段 2:取当前会话的虚拟化列表状态(按 active_index 索引钳制)。
    fn active_list(&self) -> &gpui::ListState {
        let i = self.set.active_index();
        &self.lists[i.min(self.lists.len() - 1)]
    }

    /// 生效的 (model, base_url, key):预设 + 自定义覆盖解析。
    fn effective(&self) -> (String, String, String) {
        chat::resolve_connection(self.preset(), &self.connection)
    }

    /// 清空当前会话内容(保留标签)。把输入框一并清空,避免视觉残留。
    pub(super) fn clear_active(&mut self, window: &mut Window, cx: &mut Context<Workbench>) {
        let s = self.set.active_mut();
        s.messages.clear();
        s.title.clear();
        s.error = None;
        s.sending = false;
        s.draft.clear();
        s.generation = s.generation.wrapping_add(1);
        self.inputs.message.update(cx, |st, cx| {
            st.set_value("", window, cx);
            st.focus(window, cx);
        });
        self.persist();
        cx.notify();
    }

    fn save_draft(&mut self, cx: &mut Context<Workbench>) {
        let draft = self.inputs.message.read(cx).value().to_string();
        self.set.active_mut().draft = draft;
    }

    fn load_draft(&mut self, window: &mut Window, cx: &mut Context<Workbench>) {
        let draft = self.set.active().draft.clone();
        self.inputs.message.update(cx, |st, cx| {
            st.set_value(draft, window, cx);
            st.focus(window, cx);
        });
    }

    pub(super) fn add_session(&mut self, window: &mut Window, cx: &mut Context<Workbench>) {
        self.save_draft(cx);
        // 阶段 14:离开当前会话前记下滚动位置(切 active 之前,读的还是旧会话的 ListState)。
        self.capture_active_scroll();
        // 已有空会话(还没发首条消息)就切过去,不再新建一个——否则连点 +
        // 会堆出一排同名「新对话」空标签,彼此无法区分(2026-11-18 用户反馈)。
        if let Some(empty) = self.set.find_empty_session() {
            self.connection_error = None;
            if self.set.switch(empty) {
                self.load_draft(window, cx);
                self.apply_session_nav();
            }
            self.persist();
            cx.notify();
            return;
        }
        if self.set.sessions.len() >= chat::MAX_SESSIONS {
            self.connection_error = Some(t("Conversation limit reached.").to_string());
            cx.notify();
            return;
        }
        self.connection_error = None;
        self.set.add();
        self.lists.push(gpui::ListState::new(
            0,
            gpui::ListAlignment::Bottom,
            zpx(512.),
        ));
        self.load_draft(window, cx);
        self.apply_session_nav();
        self.persist();
        cx.notify();
    }

    /// 把一条只读历史会话「在聊天窗口打开」:派生(或复用)一个自建续聊窗口。
    /// 原历史/磁盘/SQLite 全程只读,转录只被复制进 Hindsight 自己的会话里,
    /// 之后发消息带上全部历史上下文(prepare_send 把 s.messages 整体当 history),
    /// 新消息只落 chat_sessions.json。切换这个标签即「切换聊天窗口」。
    pub(super) fn open_history_in_chat(
        &mut self,
        source_key: &str,
        title: String,
        transcript: &[TranscriptMessage],
        agent: AgentId,
        project_path: String,
        project_name: String,
        host: String,
        window: &mut Window,
        cx: &mut Context<Workbench>,
    ) {
        self.save_draft(cx);
        // 阶段 14:离开当前会话前记下滚动位置(切 active 之前,读的还是旧会话的 ListState)。
        self.capture_active_scroll();
        let messages = chat::transcript_to_chat_messages(transcript);
        let (_id, is_new) = self
            .set
            .open_from_source(source_key, title, messages, agent);
        // 派生/复用都刷新一次项目归属:同一条历史再次打开时也能拿到最新的绑定。
        let active = self.set.active_mut();
        active.source_project_path = project_path;
        active.source_project_name = project_name;
        active.source_host = host;
        if is_new {
            // item_count 先给 0,阶段 2 的渲染对账会按该派生会话的真实
            // 消息数 splice 对齐(避免这里重复算 transcript 长度)。
            self.lists.push(gpui::ListState::new(
                0,
                gpui::ListAlignment::Bottom,
                zpx(512.),
            ));
        }
        // open_from_source 已把 active_id 指向目标窗口(新建或复用)
        self.load_draft(window, cx);
        self.apply_session_nav();
        self.persist();
        cx.notify();
    }

    /// 点「保存」:校验 URL 后把三个输入框写成生效配置并持久化。
    /// 非法地址不会生效,避免把 Bearer key 发给畸形/非 http(s) 目标。
    pub(super) fn apply_connection(&mut self, cx: &mut Context<Workbench>) {
        let base_url = self.inputs.url.read(cx).value().trim().to_string();
        let model = self.inputs.model.read(cx).value().trim().to_string();
        let api_key = self.inputs.key.read(cx).value().to_string();
        // 仅当用户填了自定义地址时才校验;留空表示回落内置预设。
        if !base_url.is_empty() {
            if let Err(e) = chat::validate_base_url(&base_url) {
                self.connection_error = Some(base_url_error_message(e));
                cx.notify();
                return;
            }
        }
        self.connection_error = None;
        self.connection = chat::ConnectionOverride {
            base_url,
            model,
            api_key,
        };
        save_connection(&self.connection);
        cx.notify();
    }

    /// 点「重置」:清空输入框与生效配置,回落到纯内置预设。
    pub(super) fn reset_connection(&mut self, window: &mut Window, cx: &mut Context<Workbench>) {
        for input in [&self.inputs.url, &self.inputs.model, &self.inputs.key] {
            input.update(cx, |st, cx| st.set_value("", window, cx));
        }
        self.connection = chat::ConnectionOverride::default();
        self.connection_error = None;
        save_connection(&self.connection);
        cx.notify();
    }

    /// 「添加模型」:把"添加模型"表单(显示名/Model ID/Base URL/API Key)
    /// 打成一个自定义档位,加入下拉并持久化。返回 true=成功(弹窗可关闭),
    /// false=校验失败(弹窗留在表单上改)。与连接覆盖三格完全解耦。
    pub(super) fn add_custom_model(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Workbench>,
    ) -> bool {
        let label = self.inputs.new_label.read(cx).value().trim().to_string();
        let id = self.inputs.new_id.read(cx).value().trim().to_string();
        let base_url = self.inputs.new_url.read(cx).value().trim().to_string();
        let api_key = self.inputs.new_key.read(cx).value().to_string();
        if id.is_empty() || base_url.is_empty() {
            self.connection_error = Some(t("Model ID and Base URL are required.").to_string());
            cx.notify();
            return false;
        }
        if let Err(e) = chat::validate_base_url(&base_url) {
            self.connection_error = Some(base_url_error_message(e));
            cx.notify();
            return false;
        }
        let label = if label.is_empty() { id.clone() } else { label };
        self.library.custom.push(ModelPreset {
            label,
            id,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            custom: true,
            group: "custom".into(),
            ..Default::default()
        });
        self.connection_error = None;
        for input in [
            &self.inputs.new_label,
            &self.inputs.new_id,
            &self.inputs.new_url,
            &self.inputs.new_key,
        ] {
            input.update(cx, |st, cx| st.set_value("", window, cx));
        }
        self.rebuild_models(cx);
        true
    }

    /// 「删除」某个自定义/网关档位(内置档不可删)。重索引所有会话的 model_ix。
    pub(super) fn remove_model(&mut self, ix: usize, cx: &mut Context<Workbench>) {
        if ix >= self.models.len() || !self.models[ix].custom {
            return; // 内置档或越界:忽略
        }
        let target = self.models[ix].clone();
        // 从两个来源数组里按 (id, base_url) 移除
        self.library
            .custom
            .retain(|m| m.id != target.id || m.base_url != target.base_url);
        self.library
            .gateway
            .retain(|m| m.id != target.id || m.base_url != target.base_url);
        // 删档位会让其后的下标左移/失效,逐个会话修正
        for s in &mut self.set.sessions {
            s.model_ix = chat::reindex_model_ix(s.model_ix, ix);
        }
        self.rebuild_models(cx);
    }

    /// 切换「自动发现本机 agent CLI 模型」开关。关→开时重新跑一次 CLI /model 发现。
    pub(super) fn toggle_auto_discover(&mut self, cx: &mut Context<Workbench>) {
        self.library.auto_discover = !self.library.auto_discover;
        let (discovered, cli_ok) = if self.library.auto_discover {
            discover_models()
        } else {
            (Vec::new(), false)
        };
        self.discovered = discovered;
        self.cli_ok = cli_ok;
        self.rebuild_models(cx);
    }

    /// 切换「允许 CLI 执行工具并显示命令输出」开关。默认关;开启等价于
    /// codebuddy -y,工具会真实执行命令/读写文件,需用户明确开启。
    pub(super) fn toggle_allow_cli_tools(&mut self, cx: &mut Context<Workbench>) {
        self.allow_cli_tools = !self.allow_cli_tools;
        cx.notify();
    }

    /// 网关 `/v1/models` 刷新结果入库(替换网关段,去重合并)。
    pub(super) fn apply_gateway_models(
        &mut self,
        models: Vec<ModelPreset>,
        cx: &mut Context<Workbench>,
    ) {
        self.refreshing_models = false;
        self.library.gateway = models;
        self.connection_error = None;
        self.rebuild_models(cx);
    }

    /// 用户点发送:改当前会话状态并返回后台请求参数。
    fn prepare_send(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Workbench>,
    ) -> Option<SendJob> {
        // 当前会话正在等回复:忽略重复发送(回车与按钮共用同一守卫)
        if self.set.active().sending {
            return None;
        }
        let text = self.inputs.message.read(cx).value().trim().to_string();
        if text.is_empty() {
            return None;
        }
        // 通道由所选中预设决定:CLI 发现的模型走 CodeBuddy CLI 会话
        // (自带内网登录态、--resume 续多轮);用户自定义 endpoint/Ollama 走 HTTP。
        let via_cli = self.preset().via_cli;
        let model_id = self.preset().id.clone();
        let cli_resume = self.set.active().cli_session_id.clone();

        // HTTP 通道仍走 decide_send + base_url 校验;CLI 通道无需 url/key。
        let (model, base_url, key) = self.effective();
        if !via_cli {
            match chat::decide_send(&text, &model, &base_url) {
                SendAction::Empty => return None,
                SendAction::Unconfigured(_) => {
                    self.set.active_mut().error =
                        Some(t("Set a model and API base URL in chat settings first.").to_string());
                    cx.notify();
                    return None;
                }
                SendAction::Ready(_) => {}
            }
            // 发送前二次校验最终 base_url(不让 key 流向畸形目标)。
            if let Err(e) = chat::validate_base_url(&base_url) {
                self.set.active_mut().error = Some(base_url_error_message(e));
                cx.notify();
                return None;
            }
        }

        let (session_id, gen, agent, history) = {
            let s = self.set.active_mut();
            s.error = None;
            if s.title.is_empty() {
                s.title = chat::derive_title(&text);
            }
            let now = chrono::Utc::now().timestamp_millis();
            s.messages.push(ChatMessage {
                role: ChatRole::User,
                content: text.clone(),
                timestamp: now,
                kind: ChatMessageKind::Normal,
            });
            s.sending = true;
            s.draft.clear();
            s.generation = s.generation.wrapping_add(1);
            (s.id, s.generation, s.agent, s.messages.clone())
        };
        self.inputs.message.update(cx, |st, cx| {
            st.set_value("", window, cx);
            st.focus(window, cx);
        });
        self.persist();
        cx.notify();

        let body = if via_cli {
            String::new()
        } else {
            chat::build_request_body(&model, agent, &history).to_string()
        };
        let url = if via_cli {
            String::new()
        } else {
            chat::completions_url(&base_url).unwrap_or_default()
        };
        Some(SendJob {
            url,
            key: if via_cli { String::new() } else { key },
            body,
            session_id,
            generation: gen,
            via_cli,
            model_id,
            prompt: text,
            cli_resume,
            allow_tools: self.allow_cli_tools,
        })
    }
}

/// 后台线程要执行的发送请求(带会话归属,便于回复归档)。
/// `via_cli=true` 走 CodeBuddy CLI 会话通道(用 model_id/prompt/cli_resume,
/// 忽略 url/key/body);否则走原 OpenAI-compatible HTTP 直连(url/key/body)。
struct SendJob {
    url: String,
    key: String,
    body: String,
    session_id: u64,
    generation: u64,
    via_cli: bool,
    model_id: String,
    prompt: String,
    cli_resume: Option<String>,
    /// 是否给 CLI 会话加 -y 放行工具(命令/输出会实时显示)
    allow_tools: bool,
}

/// 把一条 CLI 过程(思考/命令调用/命令输出)作为 Tool 消息追加到会话。
/// 这类消息在聊天窗口渲染成等宽卡片,且不会拼进 HTTP 请求体。
fn push_process(s: &mut hindsight_core::chat::ChatSessionData, content: String) {
    s.messages.push(ChatMessage {
        role: ChatRole::Assistant,
        content,
        timestamp: chrono::Utc::now().timestamp_millis(),
        kind: ChatMessageKind::Tool,
    });
}

/// 发送结果:回复文本 + 可选的 CLI 会话 id(用于下一轮 --resume 续接)。
struct SendOutcome {
    reply: String,
    cli_session_id: Option<String>,
}

/// 后台线程执行 HTTP 直连发送(阻塞),委托给 core 的可测函数。
/// CLI 会话通道走 `send_cli_stream`(流式),不经此函数。
fn do_send(job: SendJob) -> Result<SendOutcome, String> {
    let text = chat::send_once(&job.url, &job.key, &job.body)?;
    Ok(SendOutcome {
        reply: text,
        cli_session_id: None,
    })
}

/// 三段布局(header / 消息流 / 输入行)组装,抽成自由函数以便无头渲染测试复用。
/// `flex_1 + min_h_0` 让消息流吃掉剩余高度,`flex_shrink_0` 让输入行固定在底部。
/// TextView 的 Markdown 解析与行高是在构造那一刻按可用宽度固化的(详情页
/// `markdown_body` 把主题写进 id 是同一套道理)。聊天页里抽屉展开、缩放档位、
/// 窗口宽度、深浅色任一变化都会改变正文可用宽度;把这些因子写进元素 id,让
/// GPUI 重新解析而不是复用旧测量结果,否则长正文会留下上一帧的残影、行叠显。
/// 宽度按 32px 分桶,免得拖动窗口时每像素都重建整棵消息树。
pub(super) fn chat_layout_key(dark: bool, zoom: u16, viewport_width: f32) -> String {
    format!(
        "{}-{}-{}",
        u8::from(dark),
        zoom,
        (viewport_width / 32.) as i32
    )
}

/// 布局批次 L1:右区栏头「工作区」组的单一 Code 入口。底层 Files/Diff 仍是
/// 内部子状态(按会话记模式、持久化、detail 链路复用),这里只在用户可见层
/// 把两个 tab 合成一个:Files 或 Diff 当前态都视为选中,点它统一落到 Files
/// (代码模式主体内部再按选中的文件决定预览 / 并排 diff)。
fn workspace_code_tab(
    current: right_panel::RightPanelMode,
    entity: &gpui::Entity<Workbench>,
    theme: &gpui_component::Theme,
) -> AnyElement {
    let foreground = theme.foreground;
    let muted = theme.muted_foreground;
    let primary = theme.primary;
    let is_current = matches!(
        current,
        right_panel::RightPanelMode::Files | right_panel::RightPanelMode::Diff
    );
    let e = entity.clone();
    div()
        .id("right-mode-code")
        .flex_shrink_0()
        .px(SPACE_XS)
        .h(zpx(28.))
        .flex()
        .items_center()
        .cursor_pointer()
        .text_size(FONT_CAPTION)
        .text_color(if is_current { foreground } else { muted })
        .when(is_current, |d| d.border_b_2().border_color(primary))
        .hover(move |s| s.bg(muted.opacity(0.4)))
        .child(t("Code"))
        .on_click(move |_, window, cx| {
            e.update(cx, |this: &mut Workbench, cx| {
                this.set_right_mode(right_panel::RightPanelMode::Files, window, cx);
            });
        })
        .into_any_element()
}

/// 用户气泡的纯文本正文。气泡自身只给 `max_w(85%)`、靠内容撑宽；正文外层必须
/// 有确定宽度，否则 GPUI 会先用 0 宽量文字，把「一字一行」写进测量缓存，长消息
/// 最终被压成只剩内边距的一条竖线（2026-11-19 用户截图）。抽成函数便于几何回归。
pub(super) fn chat_user_content(text: SharedString, foreground: Hsla) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .text_size(FONT_CAPTION)
        .text_color(foreground)
        .child(text)
        .into_any_element()
}

/// 消息流的中间层必须是 flex 容器:抽屉并排(h_flex)时,消息流侧若为 div,
/// 内部气泡会拿不到宽度被压成「一字一行」(测试 chat_long_bubbles 回归)。
/// flex_1 + min_h_0 + w_full 让带 overflow_y_scroll 的 messages 拿到确定高度,
/// 超长转录被裁剪在消息区内、不挤占 header / 输入行。
pub(crate) fn chat_message_layer(messages: AnyElement) -> AnyElement {
    v_flex()
        .flex_1()
        .min_h_0()
        .w_full()
        .child(messages)
        .into_any_element()
}

#[cfg(test)]
pub(crate) fn chat_column(
    bg: Hsla,
    header: AnyElement,
    messages: AnyElement,
    input: AnyElement,
) -> AnyElement {
    chat_column_with_drawer(bg, header, messages, input, None)
}

/// 阶段 3 / B5、B6、决策 1:聊天页左右 40:60 常驻分栏。左栏 = 28px 栏头 +
/// `chat_message_layer` 消息流 + 输入行;右栏 = 栏头 + 主体(常驻,border_l_1)。
/// 两栏都 `min_w_0`、外层 `min_h_0`,宽度用 `relative(0.4)/relative(0.6)`
/// 不写死像素(约束卡)。`collapsed` 收起右栏只留竖条、`focus` 让右栏占满。
/// 左栏消息流复用与历史完全相同的 `chat_message_layer`——容器结构不一致会
/// 重演「叠字 / 滚动坏 / header 消失」(底盘风险)。
pub(super) fn chat_column_with_right_panel(
    bg: Hsla,
    header: AnyElement,
    left_header: AnyElement,
    messages: AnyElement,
    input: AnyElement,
    right_header: AnyElement,
    right_body: AnyElement,
    input_nav: AnyElement,
    collapsed: bool,
    focus: bool,
) -> AnyElement {
    // 宽度靠 w(relative(0.4/0.6)) 相对 middle 取;**不能**再挂 flex_1
    // (flex:1 1 0 会把 basis 清零、两栏被 flex 均分成 1:1,无头守卫实测
    // 宽比 1.001 而非 1.5)。用 flex_shrink_0 把 relative 宽度锁成确定 basis。
    // L4:消息区外一层 relative flex 容器,chat_message_layer 结构不变(仍是
    // v_flex.flex_1 > messages),底部叠一条绝对定位的输入导航胶囊。
    let messages_with_nav = v_flex()
        .relative()
        .flex_1()
        .min_h_0()
        .w_full()
        .child(chat_message_layer(messages))
        .child(
            div()
                .absolute()
                .bottom(zpx(12.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(input_nav),
        );
    let left = v_flex()
        .w(relative(0.4))
        .flex_shrink_0()
        .min_w_0()
        .min_h_0()
        .h_full()
        .bg(bg)
        .child(div().w_full().flex_shrink_0().child(left_header))
        .child(messages_with_nav)
        .child(div().w_full().flex_shrink_0().child(input));
    let right = v_flex()
        .w(relative(0.6))
        .flex_shrink_0()
        .min_w_0()
        .min_h_0()
        .h_full()
        .border_l_1()
        .child(div().w_full().flex_shrink_0().child(right_header))
        .child(right_body);
    let middle = if focus {
        // 聚焦:右区占满主区,左聊天暂隐(right 宽度改 w_full 覆盖 relative)。
        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(right.w_full())
    } else if collapsed {
        // 收起:左聊天占满,右区只剩一条窄竖条(栏头竖排占位)。
        h_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .child(left.w_full())
            .child(
                div()
                    .id("right-panel-collapsed-strip")
                    .w(zpx(24.))
                    .h_full()
                    .flex_shrink_0()
                    .border_l_1(),
            )
    } else {
        h_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .child(left)
            .child(right)
    };
    v_flex()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .bg(bg)
        .child(div().w_full().flex_shrink_0().child(header))
        .child(middle)
        .into_any_element()
}

/// 无头 bounds 守卫复用的夹具:消息流与一条可选侧栏并排共用中间层。
/// 仅测试编译(`#[cfg(test)]`):阶段 3 起生产聊天页已改用
/// `chat_column_with_right_panel`(右区常驻),本函数只服务 chat_column 及
/// workbench.rs 的旧三段 / 抽屉几何守卫。
#[cfg(test)]
pub(super) fn chat_column_with_drawer(
    bg: Hsla,
    header: AnyElement,
    messages: AnyElement,
    input: AnyElement,
    side_panel: Option<AnyElement>,
) -> AnyElement {
    let middle = match side_panel {
        // 消息流侧复用与「无侧栏」完全相同的 chat_message_layer:两条分支若容器
        // 结构不一致,展开侧栏时 messages(带 overflow_y_scroll)拿到的高度/裁剪
        // 会不同,表现为顶部消息透到透明标签栏上叠字、且滚动异常(2026-11-19)。
        Some(panel) => h_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(chat_message_layer(messages))
            .child(panel)
            .into_any_element(),
        None => chat_message_layer(messages),
    };
    v_flex()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .bg(bg)
        .child(div().w_full().flex_shrink_0().child(header))
        .child(middle)
        .child(div().w_full().flex_shrink_0().child(input))
        .into_any_element()
}

impl Workbench {
    /// 「+ 添加自定义模型」弹窗:紧凑表单,复用连接设置里那 4 个 InputState,
    /// 确定时校验并入库(add_custom_model 返回 true 关窗、false 留在表单改)。
    /// 菜单项点击会关闭下拉,故用独立弹窗承接,而非把表单塞进菜单。
    fn open_add_model_dialog(&mut self, window: &mut Window, cx: &mut Context<Workbench>) {
        let entity = cx.entity();
        let label = self.chat.inputs.new_label.clone();
        let id = self.chat.inputs.new_id.clone();
        let url = self.chat.inputs.new_url.clone();
        let key = self.chat.inputs.new_key.clone();
        self.chat.connection_error = None;
        open_closable_dialog(window, cx, 460., move |dialog, _, cx| {
            let muted = cx.theme().muted_foreground;
            let field = |text: SharedString, input: &Entity<InputState>| {
                h_flex()
                    .w_full()
                    .gap(SPACE_SM)
                    .items_center()
                    .child(
                        div()
                            .w(zpx(92.))
                            .flex_shrink_0()
                            .text_size(FONT_CAPTION)
                            .text_color(muted)
                            .child(text),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(input).appearance(true)),
                    )
            };
            let ok_e = entity.clone();
            dialog
                .title(t("Add custom model"))
                .button_props(
                    gpui_component::dialog::DialogButtonProps::default().ok_text(t("Add")),
                )
                .child(
                    v_flex()
                        .w_full()
                        .gap(SPACE_SM)
                        .child(field(t("Display name").into(), &label))
                        .child(field(t("Model ID").into(), &id))
                        .child(field(t("Base URL").into(), &url))
                        .child(field(t("API Key").into(), &key))
                        .child(
                            div()
                                .text_size(FONT_CAPTION)
                                .text_color(muted)
                                .child(t("Model ID and Base URL are required.")),
                        ),
                )
                .footer(
                    gpui_component::dialog::DialogFooter::new()
                        .w_full()
                        .child(
                            gpui_component::dialog::DialogClose::new().child(
                                Button::new("add-model-cancel").label(t("Cancel")).outline(),
                            ),
                        )
                        .child(
                            gpui_component::dialog::DialogAction::new()
                                .child(Button::new("add-model-ok").label(t("Add")).primary()),
                        ),
                )
                .on_ok(move |_, window, cx| {
                    ok_e.update(cx, |this: &mut Workbench, cx| {
                        this.chat.add_custom_model(window, cx)
                    })
                })
        });
    }

    /// 顶部工具条 + 左右 40:60 常驻分栏(阶段 3)。顶栏是全应用唯一的自绘
    /// 标题栏;左栏 = 栏头 + 消息流 + 输入行;右栏 = 模式栏头 + 主体(常驻)。
    /// 右区主体由主 Render 的 `render_right_body(&mut self, window, cx)` 预算:
    /// 资料库整页函数(记忆/技能/洞察/清理)需 `&mut Context`,阶段 5 原样
    /// 复用挂进右区,故在 `&mut` 侧算好再以 `AnyElement` 传入本只读渲染。
    pub(super) fn render_chat(&self, cx: &Context<Self>, right_body: AnyElement) -> AnyElement {
        let theme = cx.theme();
        let state = self.right_state();
        let right_header = self.render_chat_right_panel(cx);
        chat_column_with_right_panel(
            theme.background,
            self.render_chat_header(cx),
            div().into_any_element(), // L4:顶部 28px 输入节点条移除
            self.render_chat_messages(cx),
            self.render_chat_input(cx),
            right_header,
            right_body,
            self.render_input_nav(cx), // L4:改到消息区底部浮动胶囊
            state.collapsed,
            self.right_focus,
        )
    }

    /// L4:输入轮次导航改到消息区底部浮动胶囊「第 N/M 轮 + 上/下切换」。
    /// 顶部 28px 常驻条已移除(决策:用户嫌它拖不动、占栏头)。每轮用户
    /// 输入 = 一个节点(复用 right_panel::extract_input_nodes),点数字开
    /// 浮层看全部;上/下按 message_index 滚到对应输入轮(消息流不折叠)。
    fn render_input_nav(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let session = self.chat.set.active();
        let strip = right_panel::extract_input_nodes(&session.messages, usize::MAX);
        // (message_index, summary) 抽成 Rc,Rc 让 ↑/↓ 与浮层三个闭包共享同一份
        // 节点表而不互相 move 走所有权。
        let nodes: Rc<Vec<(usize, String)>> = Rc::new(
            strip
                .nodes
                .iter()
                .map(|n| (n.message_index, n.summary.clone()))
                .collect(),
        );
        let total = nodes.len();
        if total == 0 {
            return div().into_any_element();
        }
        let entity = cx.entity().downgrade();
        let cur = self.chat.input_nav_cursor.min(total.saturating_sub(1));
        let jump = |ix: usize| {
            let e = entity.clone();
            let nodes = nodes.clone();
            move |_: &gpui::ClickEvent, _: &mut gpui::Window, cx: &mut gpui::App| {
                e.update(cx, |this: &mut Workbench, cx| {
                    this.chat.input_nav_cursor = ix;
                    this.node_scroll_to_message(nodes[ix].0, cx);
                })
                .ok();
            }
        };
        h_flex()
            .id("chat-input-nav")
            .flex_shrink_0()
            .items_center()
            .gap(SPACE_XS)
            .px(SPACE_SM)
            .py(px(4.))
            .rounded(zpx(20.))
            .bg(theme.popover)
            .border_1()
            .border_color(theme.border)
            .shadow(vec![gpui::BoxShadow {
                offset: gpui::point(px(0.), px(2.)),
                blur_radius: px(10.),
                spread_radius: px(0.),
                color: theme.muted.opacity(0.35),
                inset: false,
            }])
            .child(
                Button::new("chat-input-nav-prev")
                    .ghost()
                    .small()
                    .rounded(RADIUS_BUTTON)
                    .label("↑")
                    .on_click(jump(cur.saturating_sub(1))),
            )
            .child(
                Popover::new("chat-input-node-popover")
                    .anchor(gpui::Anchor::TopLeft)
                    .trigger(
                        Button::new("chat-input-nav-count")
                            .ghost()
                            .small()
                            .rounded(RADIUS_BUTTON)
                            .label(SharedString::from(
                                format!("第 {}/{} 轮", cur + 1, total),
                            )),
                    )
                    .content({
                        let e = entity.clone();
                        let nodes = nodes.clone();
                        move |_, _, cx| {
                            let theme = cx.theme();
                            v_flex()
                                .min_w(zpx(220.))
                                .max_h(zpx(320.))
                                .overflow_y_scrollbar()
                                .p(SPACE_XS)
                                .gap(px(2.))
                                .children(nodes.iter().enumerate().map(|(ix, (mi, summary))| {
                                    let e2 = e.clone();
                                    let mi = *mi;
                                    let label = SharedString::from(summary.clone());
                                    div()
                                        .id(SharedString::from(format!("chat-input-nav-all-{}", ix)))
                                        .px(SPACE_XS)
                                        .py(px(2.))
                                        .rounded(px(3.))
                                        .text_size(FONT_CAPTION)
                                        .text_color(theme.foreground)
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(theme.muted.opacity(0.4)))
                                        .child(label)
                                        .on_click(move |_, _, cx| {
                                            e2.update(cx, |this: &mut Workbench, cx| {
                                                this.chat.input_nav_cursor = ix;
                                                this.node_scroll_to_message(mi, cx);
                                            })
                                            .ok();
                                        })
                                        .into_any_element()
                                }))
                                .into_any_element()
                        }
                    })
                    .into_any_element(),
            )
            .child(
                Button::new("chat-input-nav-next")
                    .ghost()
                    .small()
                    .rounded(RADIUS_BUTTON)
                    .label("↓")
                    .on_click(jump((cur + 1).min(total - 1))),
            )
            // 阶段 14:一键回到最下面最新的会话。无论当前停在哪一轮,强制
            // 滚到消息末尾并把轮次游标置到最新一轮,重开软件也记得「在末尾」。
            .child(
                Button::new("chat-input-nav-latest")
                    .ghost()
                    .small()
                    .rounded(RADIUS_BUTTON)
                    .label(t("Latest"))
                    .on_click({
                        let e = entity.clone();
                        move |_: &gpui::ClickEvent, _: &mut gpui::Window, cx: &mut gpui::App| {
                            e.update(cx, |this: &mut Workbench, cx| {
                                this.chat.jump_to_latest();
                                cx.notify();
                            })
                            .ok();
                        }
                    }),
            )
            .into_any_element()
    }

    /// 阶段 8 + 阶段 2(虚拟化):点节点滚到目标轮。消息流已是 gpui::list,
    /// 直接按消息下标 `scroll_to(ListOffset)` 定位,不再用固定 88px 步距估算
    /// 像素偏移(气泡高度可变,估算本就跳不准)。浮层开合、点节点都不改
    /// 消息容器 id(`chat-messages-{session_id}`)。
    fn node_scroll_to_message(&mut self, message_index: usize, cx: &mut Context<Self>) {
        self.chat.active_list().scroll_to(gpui::ListOffset {
            item_ix: message_index,
            offset_in_item: px(0.),
        });
        // 阶段 14:用户主动跳到某轮后记下位置,重启可恢复。
        self.chat.capture_active_scroll();
        cx.notify();
    }

    /// 右功能区栏头(阶段 5 起主体由 `render_right_body` 在 &mut 侧预算)。
    /// 栏头左段遍历 `RightPanelMode::ALL` 生成两组纯文字(决策 17),当前项
    /// 前景色 + 2px 线;组间竖 hairline;右段当前模式操作。
    fn render_chat_right_panel(&self, cx: &Context<Self>) -> AnyElement {
        use right_panel::{mode_meta, ModeGroup, RightPanelMode};
        let theme = cx.theme();
        let state = self.right_state();
        let current = state.mode;

        // 栏头左段:六模式纯文字,两组之间竖 hairline。
        let mut header = h_flex()
            .id("chat-right-header")
            .w_full()
            .h(zpx(28.))
            .flex_shrink_0()
            .items_center()
            .gap(SPACE_XS)
            .px(SPACE_SM)
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.popover);
        let header_entity = cx.entity().clone();
        let mut prev_group: Option<ModeGroup> = None;
        // L1:工作区组(Files+Diff)合并为单个「Code」入口。底层 Files/Diff
        // 仍作内部子状态(按会话记模式 / 持久化 / 42 处 detail 链路全不动),
        // 只有用户可见的栏头合一:点 Code 落 Files,Diff 由代码模式主体内
        // 选中改动文件时切换呈现,不再有独立的 Diff tab。
        let mut workspace_done = false;
        for mode in RightPanelMode::ALL {
            let meta = mode_meta(mode);
            let is_workspace = meta.group == ModeGroup::Workspace;
            if is_workspace && workspace_done {
                continue; // 工作区组只出一个 Code 项
            }
            if let Some(pg) = prev_group {
                if pg != meta.group {
                    header = header.child(
                        div()
                            .id("right-mode-group-sep")
                            .w(px(1.))
                            .h(zpx(14.))
                            .flex_shrink_0()
                            .bg(theme.border),
                    );
                }
            }
            prev_group = Some(meta.group);
            if is_workspace {
                workspace_done = true;
                header = header.child(workspace_code_tab(current, &header_entity, theme));
                continue;
            }
            let is_current = mode == current;
            let entity = cx.entity().downgrade();
            header = header.child(
                div()
                    .id(SharedString::from(format!("right-mode-{}", meta.state_key)))
                    .flex_shrink_0()
                    .px(SPACE_XS)
                    .h(zpx(28.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_size(FONT_CAPTION)
                    .text_color(if is_current {
                        theme.foreground
                    } else {
                        theme.muted_foreground
                    })
                    .when(is_current, |d| d.border_b_2().border_color(theme.primary))
                    .hover(move |s| s.bg(theme.muted.opacity(0.4)))
                    .child(t(RightPanelMode::label_key(mode)))
                    .on_click(move |_, window, cx| {
                        entity
                            .update(cx, |this: &mut Workbench, cx| {
                                this.set_right_mode(mode, window, cx);
                            })
                            .ok();
                    }),
            );
        }
        // 右段:当前模式的操作占位(溢出折进 [⋯]);标题过 i18n。
        let ops_title = match current {
            RightPanelMode::Files | RightPanelMode::Diff => t("Code").to_string(),
            RightPanelMode::Cleanup => t("Clean up").to_string(),
            _ => t(current.label_key()).to_string(),
        };
        let ops_label = SharedString::from(format!("{} ▾", ops_title));
        header
            .child(div().flex_1())
            .child(
                div()
                    .text_size(FONT_CAPTION)
                    .text_color(theme.muted_foreground)
                    .child(ops_label),
            )
            .into_any_element()
    }

    /// 阶段 4 / B15–B17、B8、决策 4–6:右区文件浏览主体。
    /// 项目由当前会话派生(三级联动),按需展开目录树(忽略 target/.git/node_modules)、
    /// 只读查看器 + 已打开文件标签(按项目隔离)。无会话 / 项目不可用走两种空态。
    pub(super) fn render_right_files(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let session = self.chat.set.active();
        if session.source_key.is_none() {
            return self.right_files_empty(
                cx,
                "right-files-empty-no-session",
                t("No session yet"),
                t("Create a conversation to browse its project files"),
            );
        }
        // 三级联动:项目是当前会话的归属属性,派生而非独立选择(决策 6)。
        let project = right_panel::resolve_project_from_session(
            &session.source_project_path,
            &session.source_project_name,
        );
        if !project.usable {
            return self.right_files_empty(
                cx,
                "right-files-empty-no-project",
                t("Unknown project"),
                t("Bind project"),
            );
        }
        let tree = self.render_right_tree(cx, &project.path);
        let preview = self.render_right_preview(cx, &project.path);
        h_flex()
            .id("right-files-body")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .child(
                v_flex()
                    .id("right-files-tree")
                    .w(zpx(220.))
                    .h_full()
                    .flex_shrink_0()
                    .border_r_1()
                    .border_color(theme.border)
                    .overflow_y_scroll()
                    .p(SPACE_XS)
                    .child(tree),
            )
            .child(
                v_flex()
                    .id("right-files-preview")
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .child(preview),
            )
            .into_any_element()
    }

    /// 布局批次 L2:统一「代码」主体。左半恒为项目文件树,右半按底层子态
    /// 切换:Files = 单文件预览(复用 render_right_files 的整套骨架),
    /// Diff = 会话改动并排 diff 面板(render_changes_panel)。L1 把栏头
    /// Files/Diff 合成单个 Code 项后,两个 RightView 都经此函数,视觉上
    /// 始终是「左树 + 右内容」一套界面,不再有独立的文件 / 差异两页。
    pub(super) fn render_code_body(&self, cx: &Context<Self>) -> AnyElement {
        let mode = self.right_state().mode;
        if mode != right_panel::RightPanelMode::Diff {
            return self.render_right_files(cx);
        }
        let theme = cx.theme();
        let session = self.chat.set.active();
        if session.source_key.is_none() {
            return self.right_files_empty(
                cx,
                "right-files-empty-no-session",
                t("No session yet"),
                t("Create a conversation to browse its project files"),
            );
        }
        let project = right_panel::resolve_project_from_session(
            &session.source_project_path,
            &session.source_project_name,
        );
        if !project.usable {
            return self.right_files_empty(
                cx,
                "right-files-empty-no-project",
                t("Unknown project"),
                t("Bind project"),
            );
        }
        let tree = self.render_right_tree(cx, &project.path);
        let diff = self.render_code_diff(cx);
        let toolbar = self.render_code_toolbar(cx);
        h_flex()
            .id("right-code-body")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .child(
                v_flex()
                    .id("right-code-tree")
                    .w(zpx(220.))
                    .h_full()
                    .flex_shrink_0()
                    .border_r_1()
                    .border_color(theme.border)
                    .overflow_y_scroll()
                    .p(SPACE_XS)
                    .child(tree),
            )
            .child(
                // 右半:精简并排 diff 占满,底部叠一条图 1 式浮动胶囊工具条。
                div()
                    .id("right-code-diff")
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .child(diff)
                    .child(
                        div()
                            .absolute()
                            .bottom(zpx(16.))
                            .left_0()
                            .right_0()
                            .flex()
                            .justify_center()
                            .child(toolbar),
                    ),
            )
            .into_any_element()
    }

    /// 布局批次 L3b:图 1 式底部浮动胶囊工具条,叠在代码模式右半底部。
    /// 只读回看工具没有编辑能力,故「保存 / 撤销」做禁用占位(照搬图 1
    /// 的视觉);`↑ 第 N/M 处改动 ↓` 复用 jump_change,`< 文件 i/n >`
    /// 复用 code_step_file,「并排 / 内联」复用 code_toggle_layout。
    fn render_code_toolbar(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (file_cur, file_total, change_cur, change_total, side) =
            self.code_toolbar_state();
        let ghost = theme.muted.opacity(0.45);
        let sep = || {
            div()
                .w(px(1.))
                .h(zpx(14.))
                .flex_shrink_0()
                .bg(theme.border)
                .into_any_element()
        };
        let nav_btn = |id: &'static str, label: SharedString, forward: bool| {
            Button::new(id)
                .ghost()
                .small()
                .rounded(RADIUS_BUTTON)
                .label(label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.jump_change(forward, window, cx);
                }))
                .into_any_element()
        };
        let file_btn = |id: &'static str, label: SharedString, delta: isize| {
            Button::new(id)
                .ghost()
                .small()
                .rounded(RADIUS_BUTTON)
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.code_step_file(delta, cx);
                }))
                .into_any_element()
        };
        let layout_label = if side { t("Side by side") } else { t("Inline") };
        h_flex()
            .id("code-toolbar")
            .flex_shrink_0()
            .items_center()
            .gap(SPACE_XS)
            .px(SPACE_SM)
            .py(px(4.))
            .rounded(zpx(20.))
            .bg(theme.popover)
            .border_1()
            .border_color(theme.border)
            .shadow(vec![gpui::BoxShadow {
                offset: gpui::point(px(0.), px(2.)),
                blur_radius: px(10.),
                spread_radius: px(0.),
                color: theme.muted.opacity(0.35),
                inset: false,
            }])
            .child(
                div()
                    .text_size(FONT_LABEL)
                    .text_color(ghost)
                    .child(t("Save")),
            )
            .child(
                div()
                    .text_size(FONT_LABEL)
                    .text_color(ghost)
                    .child(t("Undo")),
            )
            .child(sep())
            .child(
                Button::new("code-layout-toggle")
                    .ghost()
                    .small()
                    .rounded(RADIUS_BUTTON)
                    .label(layout_label)
                    .on_click(cx.listener(|this, _, _, cx| this.code_toggle_layout(cx)))
                    .into_any_element(),
            )
            .child(sep())
            .child(
                div()
                    .text_size(FONT_LABEL)
                    .text_color(theme.muted_foreground)
                    .child(crate::tf!("{}/{}", change_cur, change_total)),
            )
            .child(nav_btn("code-nav-prev", t("↑").into(), false))
            .child(nav_btn("code-nav-next", t("↓").into(), true))
            .child(sep())
            .child(file_btn("code-file-prev", t("<").into(), -1))
            .child(
                div()
                    .text_size(FONT_LABEL)
                    .text_color(theme.muted_foreground)
                    .child(crate::tf!("{} {}/{}", t("File"), file_cur, file_total)),
            )
            .child(file_btn("code-file-next", t(">").into(), 1))
            .into_any_element()
    }

    /// 文件浏览空态(无会话 / 无项目两种,带稳定 id 供无头回归)。
    fn right_files_empty(
        &self,
        cx: &Context<Self>,
        id: &str,
        title: &str,
        hint: &str,
    ) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .id(SharedString::from(id.to_string()))
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .items_center()
            .justify_center()
            .gap(SPACE_XS)
            .text_size(FONT_CAPTION)
            .text_color(theme.muted_foreground)
            .child(SharedString::from(title.to_string()))
            .child(SharedString::from(hint.to_string()))
            .into_any_element()
    }

    /// 目录树:从根按需展开,命中缓存才调用 `list_dir_on_demand` 读一次。
    /// 文件夹行可点开 / 收起,文件行点开进查看器;改动清单里的文件叠 [Diff]。
    fn render_right_tree(&self, cx: &Context<Self>, project: &str) -> AnyElement {
        let changed = self.right_changed_paths(project);
        let rows = self.right_tree_rows(cx, project, "", 0, &changed);
        v_flex()
            .id("right-files-tree-rows")
            .w_full()
            .gap(px(1.))
            .children(rows)
            .into_any_element()
    }

    /// 递归构造一层目录的行(按需:仅对已展开目录取缓存内容)。
    fn right_tree_rows(
        &self,
        cx: &Context<Self>,
        project: &str,
        rel: &str,
        depth: usize,
        changed: &HashSet<String>,
    ) -> Vec<AnyElement> {
        let theme = cx.theme();
        let entries = self.right_files.cached(project, rel);
        let mut out = Vec::new();
        for e in entries {
            let child_rel = if rel.is_empty() {
                e.name.clone()
            } else {
                format!("{}/{}", rel, e.name)
            };
            let is_dir = e.kind == right_panel::DirEntryKind::Dir;
            let abs = std::path::Path::new(project).join(&child_rel);
            let key = hindsight_core::changes::path_key(&child_rel, project);
            let has_diff = changed.contains(&key);
            let entity = cx.entity().downgrade();
            let row_project = project.to_string();
            let row_rel = child_rel.clone();
            let row_abs = abs.clone();
            let is_open = is_dir && self.right_files.is_expanded(project, &child_rel);
            let label = format!(
                "{}{}{}{}",
                "  ".repeat(depth),
                if is_dir {
                    if is_open { "▾ " } else { "▸ " }
                } else {
                    "  "
                },
                e.name,
                if has_diff { "  [Diff]" } else { "" }
            );
            let row = div()
                .id(SharedString::from(format!("right-file-{}", child_rel)))
                .w_full()
                .px(SPACE_XS)
                .py(px(2.))
                .flex_shrink_0()
                .cursor_pointer()
                .rounded(px(3.))
                .text_size(FONT_CAPTION)
                .text_color(theme.foreground)
                .hover(move |s| s.bg(theme.muted.opacity(0.35)))
                .child(label)
                .when(has_diff, |this| {
                    this.child(
                        div()
                            .id("right-file-diff-tag")
                            .text_color(theme.primary)
                            .child(""),
                    )
                })
                .on_click(move |_, window, cx| {
                    entity
                        .update(cx, |this: &mut Workbench, cx| {
                            if is_dir {
                                this.right_files.toggle_dir(
                                    &row_project,
                                    &row_rel,
                                    &row_abs,
                                );
                            } else if has_diff {
                                // 阶段 7 / B9:改动文件统一切到 Diff 并定位。
                                this.open_chat_file(
                                    row_rel.clone(),
                                    ContextTab::Diff,
                                    window,
                                    cx,
                                );
                            } else {
                                this.right_files
                                    .open_file(&row_project, &row_rel);
                            }
                            cx.notify();
                        })
                        .ok();
                })
                .into_any_element();
            out.push(row);
            if is_open {
                out.extend(self.right_tree_rows(cx, project, &child_rel, depth + 1, changed));
            }
        }
        out
    }

    /// 从当前会话的改动清单取归一化路径集合(命中 detail.changes.files),
    /// 供树节点 / 已打开文件叠 [Diff] 标记。远程会话无本地改动则为空。
    fn right_changed_paths(&self, project: &str) -> HashSet<String> {
        let Some(detail) = &self.detail else {
            return HashSet::new();
        };
        detail
            .changes
            .files
            .iter()
            .map(|f| hindsight_core::changes::path_key(&f.path, project))
            .collect()
    }

    /// 只读查看器:一排已打开文件标签(按项目隔离,可关闭)+ 当前文件的
    /// 只读文本预览(TextView::markdown 包 ```text fence,和详情页预览同款)。
    fn render_right_preview(&self, cx: &Context<Self>, project: &str) -> AnyElement {
        let theme = cx.theme();
        let files = self.right_files.files_for(project);
        let entity = cx.entity().downgrade();
        let proj = project.to_string();
        let mut tabs = h_flex()
            .id("right-files-tabs")
            .w_full()
            .flex_shrink_0()
            .h(zpx(28.))
            .gap(SPACE_XS)
            .px(SPACE_XS)
            .border_b_1()
            .border_color(theme.border)
            .overflow_x_scroll();
        for f in files {
            let active = self.right_files.active_file() == Some(f.as_str());
            let f2 = f.clone();
            let proj2 = proj.clone();
            let e2 = entity.clone();
            tabs = tabs.child(
                h_flex()
                    .id(SharedString::from(format!("right-tab-{}", f)))
                    .flex_shrink_0()
                    .items_center()
                    .gap(SPACE_XS)
                    .px(SPACE_XS)
                    .h(zpx(24.))
                    .rounded(px(3.))
                    .when(active, |t| t.bg(theme.primary.opacity(0.12)))
                    .text_size(FONT_CAPTION)
                    .text_color(theme.foreground)
                    .child(clip_display(&f, 20))
                    .child("×")
                    .on_click(move |_, _, cx| {
                        if active {
                            e2.update(cx, |this: &mut Workbench, cx| {
                                this.right_files.close_file(&proj2, &f2);
                                cx.notify();
                            })
                            .ok();
                        } else {
                            let fp = f2.clone();
                            e2.update(cx, |this: &mut Workbench, cx| {
                                this.right_files.set_active(&fp);
                                cx.notify();
                            })
                            .ok();
                        }
                    }),
            );
        }
        let body = match self.right_files.active_file() {
            Some(rel) => {
                let abs = std::path::Path::new(project).join(rel);
                // P1:走 (path,mtime,len) 文本缓存,命中即复用,不再每帧同步读盘。
                match self.right_files.preview_text(&abs) {
                    Some(fenced) => {
                        let themed_id: SharedString = format!(
                            "right-preview-{}",
                            if theme.mode.is_dark() { "dark" } else { "light" }
                        )
                        .into();
                        div()
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .w_full()
                            .overflow_y_scrollbar()
                            .child(TextView::markdown(themed_id, fenced).selectable(true))
                            .into_any_element()
                    }
                    None => self.right_files_empty(
                        cx,
                        "right-files-preview-empty",
                        t("Select a file to preview"),
                        t("Can't read this file here: missing, too large, or not text"),
                    ),
                }
            }
            None => self.right_files_empty(
                cx,
                "right-files-preview-empty",
                t("Select a file to preview"),
                t("Pick a file from the tree on the left"),
            ),
        };
        v_flex()
            .id("right-files-preview-inner")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .child(tabs)
            .child(body)
            .into_any_element()
    }

    /// 阶段 3 / 决策 19:右区状态按会话(source_key)记;纯新建会话用固定 key,
    /// 保证同一空会话窗口内切模式 / 收起也能还原。
    pub(super) fn right_session_key(&self) -> String {
        self.chat
            .set
            .active()
            .source_key
            .clone()
            .unwrap_or_else(|| "__new_chat__".to_string())
    }

    /// 当前会话的右区状态(缺省 = Default:Files / 展开 / 空筛选)。
    pub(super) fn right_state(&self) -> right_panel::RightSessionState {
        self.right_by_session.get(&self.right_session_key())
    }

    /// 切右区模式(写回按会话状态)。阶段 5 会在此承接 show_page 副作用。
    pub(super) fn set_right_mode(
        &mut self,
        mode: right_panel::RightPanelMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self.right_session_key();
        self.right_by_session.set_mode(&key, mode);
        self.right_focus = false;
        if mode == right_panel::RightPanelMode::Files {
            self.ensure_files_root();
        }
        // 阶段 7 / B7:改动面板读 self.detail.changes,切到 Diff 时按需加载
        // 来源会话详情(同步置 loading 态),保证差异主体有数据。
        if mode == right_panel::RightPanelMode::Diff {
            if let Some(source_key) = self.chat.set.active().source_key.clone() {
                if !self.detail.as_ref().is_some_and(|d| d.meta.key == source_key) {
                    self.open_detail(&source_key, None, window, cx);
                }
            }
        }
        // 阶段 5 / 决策 19、21:承接原 show_page 的副作用(进洞察重载统计、
        // 进记忆重载记忆文档、进技能扫描)。迁移后 page 恒为 Chat,而
        // reload_insights/reload_memories 仍按 page 守卫,故临时切 page 调
        // reload_page 再恢复,避免复制一套加载逻辑。
        let saved_page = self.page;
        match mode {
            right_panel::RightPanelMode::Insights => {
                self.page = Page::Insights;
                self.reload_page(cx);
            }
            right_panel::RightPanelMode::Memory => {
                self.page = Page::Memory;
                self.reload_page(cx);
            }
            right_panel::RightPanelMode::Skills => self.enter_skills(cx),
            _ => {}
        }
        self.page = saved_page;
        cx.notify();
    }

    /// 阶段 4 / 决策 6:文件浏览根目录按需展开一次并缓存。render 是只读的,
    /// 故在 &mut 入口(启动 / 进 Chat 页 / 切会话 / 切 Files)调用。项目由当前
    /// 会话派生,切会话即换 key,已打开文件仍按项目隔离还原。
    pub(super) fn ensure_files_root(&mut self) {
        let session = self.chat.set.active();
        let project = right_panel::resolve_project_from_session(
            &session.source_project_path,
            &session.source_project_name,
        );
        if !project.usable {
            return;
        }
        if !self.right_files.is_expanded(&project.path, "") {
            self.right_files.toggle_dir(
                &project.path,
                "",
                std::path::Path::new(&project.path),
            );
        }
    }

    /// chevron:切当前会话右区的收起态(取代旧 context_open 显隐判定)。
    fn toggle_right_collapsed(&mut self, cx: &mut Context<Self>) {
        let key = self.right_session_key();
        let cur = self.right_by_session.get(&key).collapsed;
        self.right_by_session.set_collapsed(&key, !cur);
        self.right_focus = false;
        cx.notify();
    }

    /// 当前聊天会话是否展开了 Context 抽屉(过渡期:右区 Files 占位主体仍复用
    /// 详情页 Files/Diff/Preview 预览,故保留按会话的展开记忆)。
    pub(super) fn chat_context_open(&self) -> bool {
        let Some(key) = self.chat.set.active().source_key.as_deref() else {
            return false;
        };
        self.context_open.get(key).copied().unwrap_or(false)
    }

    /// 聊天页 chevron:按会话 key 幂等翻转右区收起态(阶段 3),并按需把来源
    /// 会话的只读详情加载进 self.detail,供过渡期 Files 预览复用(context_open
    /// 仍用于占位主体内的预览显隐,但右区本身常驻、不再由它决定)。
    fn toggle_chat_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.chat.set.active().source_key.clone() else {
            self.toggle_right_collapsed(cx);
            return;
        };
        let open = !self.context_open.get(&key).copied().unwrap_or(false);
        self.context_open.insert(key.clone(), open);
        // 展开右区(= 不收起),并切回 Files 作为 chevron 的默认落点。
        self.right_by_session.set_collapsed(&key, !open);
        self.right_focus = false;
        let matches = self.detail.as_ref().is_some_and(|d| d.meta.key == key);
        if matches {
            if let Some(detail) = &mut self.detail {
                detail.context.open = open;
                detail.msg_list.remeasure();
            }
        } else if open {
            self.open_detail(&key, None, window, cx);
        }
        cx.notify();
    }

    /// 阶段 5d:聊天页当前会话操作的公共落点。详情页的导出 / 收藏 / 删除
    /// 等回调都读 self.detail.meta,而聊天窗口可能还没加载 detail——这里先
    /// 按 source_key 按需 open_detail(同步置 loading 态,meta 已填),再执行
    /// 传入的动作,保证「点一下就有反应」且与详情页行为一致。
    fn run_chat_detail_action(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        action: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>),
    ) {
        if let Some(key) = self.chat.set.active().source_key.clone() {
            if !self.detail.as_ref().is_some_and(|d| d.meta.key == key) {
                self.open_detail(&key, None, window, cx);
            }
        }
        action(self, window, cx);
    }

    /// 绑定项目对话框:聊天页没有现成 detail 时先按 source_key 加载一份,
    /// 之后复用详情页的对话框与 `apply_project_binding` 写入路径。
    fn open_chat_bind_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.chat.set.active().source_key.clone() else {
            return;
        };
        if !self.detail.as_ref().is_some_and(|d| d.meta.key == key) {
            self.open_detail(&key, None, window, cx);
        }
        self.open_bind_dialog(window, cx);
    }

    /// 聊天正文里点文件链接 / 改动卡 Diff 的统一落点:展开右区并切到
    /// Files(决策 19「不能断链」),选中该文件给过渡期预览复用。
    /// `path` 是与 `detail.context.selected` 同一套的路径字符串。
    fn open_chat_file(
        &mut self,
        path: String,
        tab: ContextTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(key) = self.chat.set.active().source_key.clone() else {
            // 纯新建对话没有项目归属,右区 Files 走空态;交回调用方回退。
            return false;
        };
        // 阶段 7 / B9:改动卡 / 文件 [差异] 入口(ContextTab::Diff)统一切到
        // Diff 模式并定位;普通文件链接切 Files。右区常驻、展开、清聚焦。
        let is_diff = matches!(tab, ContextTab::Diff);
        let mode = if is_diff {
            right_panel::RightPanelMode::Diff
        } else {
            right_panel::RightPanelMode::Files
        };
        self.set_right_mode(mode, window, cx);
        self.context_open.insert(key.clone(), true);
        // 阶段 15:返回值 = 是否成功在应用内处理。Diff 切到改动面板算已处理;
        // Files/Preview 只有把项目内文件登记进 right_files 才算成功。项目外
        // 绝对路径(strip_prefix 失败)或项目不可用返回 false,由
        // handle_chat_link_click 回退 open_session_href,不再静默。
        let mut handled = is_diff;
        if !is_diff {
            let session = self.chat.set.active();
            let project = right_panel::resolve_project_from_session(
                &session.source_project_path,
                &session.source_project_name,
            );
            if project.usable {
                let rel = std::path::Path::new(&path)
                    .strip_prefix(&project.path)
                    .ok()
                    .map(|p| p.to_string_lossy().replace('\\', "/"));
                if let Some(rel) = rel {
                    self.right_files.open_file(&project.path, &rel);
                    handled = true;
                }
            }
        }
        // detail.context.selected/tab 供差异定位与 [跳回消息] 复用。
        if let Some(detail) = &mut self.detail {
            if detail.meta.key == key {
                detail.context.open = true;
                detail.context.selected = Some(path);
                detail.context.tab = tab;
                detail.msg_list.remeasure();
            }
        }
        cx.notify();
        handled
    }

    /// 顶部工具条里的项目入口:可点 chip(在文件管理器打开目录)、Context 抽屉
    /// chevron、以及 Bind project / Copy absolute path 菜单。只对「从历史派生」
    /// 的会话显示——纯新建对话没有项目归属。文案全部复用详情页已有 key。
    fn render_chat_project_controls(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let session = self.chat.set.active();
        if session.source_key.is_none() {
            return Vec::new();
        }
        let theme = cx.theme();
        let usable = context_project_usable(&session.source_project_path);
        let chip = project_badge(
            "chat-project",
            if usable {
                session.source_project_path.as_str()
            } else {
                ""
            },
            if usable {
                session.source_project_name.clone()
            } else {
                t("Unknown project").to_string()
            },
            theme,
        );
        let open = self.chat_context_open();
        let toggle_entity = cx.entity().clone();
        let toggle = div()
            .id("chat-context-toggle")
            .flex_shrink_0()
            .size(zpx(20.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(RADIUS_BADGE)
            .cursor_pointer()
            .text_color(theme.muted_foreground)
            .hover(|style| style.bg(theme.muted))
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(if open {
                    t("Hide project context")
                } else {
                    t("Show project context")
                })
                .build(window, cx)
            })
            .on_click(move |_, window, cx| {
                toggle_entity.update(cx, |this: &mut Workbench, cx| {
                    this.toggle_chat_context(window, cx);
                });
            })
            .child(
                icon(if open {
                    "icons/chevron-down.svg"
                } else {
                    "icons/chevron-right.svg"
                })
                .with_size(zpx(12.)),
            )
            .into_any_element();
        let bind_entity = cx.entity().clone();
        let path = session.source_project_path.clone();
        let more = Button::new("chat-project-more")
            .ghost()
            .small()
            .rounded(RADIUS_BUTTON)
            .icon(icon("icons/more-horizontal.svg").with_size(zpx(14.)))
            .dropdown_menu(move |menu, _, _| {
                let bind_entity = bind_entity.clone();
                let path = path.clone();
                menu.min_w(zpx(210.))
                    .item(
                        PopupMenuItem::new(t("Bind project"))
                            .icon(icon("icons/folder.svg").with_size(zpx(15.)))
                            .on_click(move |_, window, cx| {
                                bind_entity.update(cx, |this: &mut Workbench, cx| {
                                    this.open_chat_bind_dialog(window, cx);
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new(t("Copy absolute path"))
                            .icon(icon("icons/copy.svg").with_size(zpx(15.)))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
                            }),
                    )
            });
        vec![chip, toggle, more.into_any_element()]
    }

    /// 阶段 2b / B2b:面包屑分组树「点开才懒加载」。Popover 的 on_open_change
    /// 在打开时调用;按顶栏当前 agent 查该 agent 全部会话(决策 14,不受侧栏 12 条
    /// 上限),写进 chat.tree_sessions,render 里据此画分组树。切 agent 后(tree_agent
    /// 不同)也重查,保证三级联动里会话列表整体换(决策 1)。
    fn prepare_chat_tree(&mut self, cx: &mut Context<Self>) {
        let agent = self.selected_agent;
        // 同一 agent 且已加载过就不重复查(每次重开 Popover 仍会触发,但缓存有效)
        if self.chat.tree_agent == agent && !self.chat.tree_sessions.is_empty() {
            return;
        }
        self.chat.tree_loading = true;
        self.chat.tree_agent = agent;
        let mut filter = self.current_filter();
        filter.agents = agent.into_iter().collect();
        filter.favorite_only = false;
        filter.roots_only = false; // 全量,连子会话一起
        filter.limit = i64::MAX; // 决策 14:不受 12 条 / 分页上限
        filter.offset = 0;
        if let Ok((sessions, _)) = self.store.list_sessions(&filter) {
            self.chat.tree_sessions = sessions;
        } else {
            self.chat.tree_sessions.clear();
        }
        self.chat.tree_loading = false;
        cx.notify();
    }

    /// 分组树内容:加载中占位;否则 group_chat_tree 聚合 → 已收藏置顶 + 按项目折叠。
    /// 点会话行走 open_sidebar_session_in_chat(后台加载转录→派生聊天窗口→切 Chat);
    /// 新建会话统一走顶栏 +(不在此放按钮);会话被收藏时行首有标记。
    /// 折叠态复用 session_groups_collapsed。
    fn render_chat_tree_body(&self, entity: &Entity<Workbench>, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        if self.chat.tree_loading {
            return div()
                .w(px(320.))
                .p(SPACE_LG)
                .text_size(FONT_CAPTION)
                .text_color(muted)
                .child("…")
                .into_any_element();
        }
        let groups = right_panel::group_chat_tree(&self.chat.tree_sessions);
        let active_key = self
            .chat
            .set
            .active()
            .source_key
            .clone()
            .unwrap_or_default();
        let mut col = v_flex()
            .id("chat-tree-body")
            .w(px(320.))
            .max_h(TREE_POPOVER_H)
            .min_h_0()
            .overflow_y_scroll()
            .p(SPACE_SM)
            .gap(SPACE_XS)
            .child(
                div()
                    .px(SPACE_SM)
                    .pb(SPACE_XS)
                    .text_size(FONT_CAPTION)
                    .text_color(muted)
                    .child(format!(
                        "{} · ⌘K {}",
                        t("Conversation"),
                        t("Search sessions")
                    )),
            );
        for g in groups {
            let collapsed = self
                .session_groups_collapsed
                .get(&g.path)
                .copied()
                .unwrap_or(false);
            let group_path = g.path.clone();
            let label = if g.starred {
                SharedString::from(format!("{} {}", "\u{2606}", t("Starred")))
            } else if g.name.is_empty() {
                SharedString::from(t("Unknown project"))
            } else {
                SharedString::from(g.name.clone())
            };
            let count = g.entries.len();
            let chevron = if collapsed { "▸ " } else { "▾ " };
            let toggle_e = entity.clone();
            let header = h_flex()
                .id(SharedString::from(format!("chat-tree-group-{}", g.path)))
                .w_full()
                .px(SPACE_SM)
                .py(SPACE_XS)
                .gap(SPACE_XS)
                .items_center()
                .hover(|s| s.bg(theme.muted.opacity(0.4)))
                .rounded(px(4.))
                .child(
                    div()
                        .text_size(FONT_CAPTION)
                        .font_semibold()
                        .text_color(theme.foreground)
                        .child(format!("{chevron}{label} ({count})")),
                )
                .on_click(move |_, _window, cx| {
                    toggle_e.update(cx, |this: &mut Workbench, cx| {
                        let entry = this
                            .session_groups_collapsed
                            .entry(group_path.clone())
                            .or_insert(false);
                        *entry = !*entry;
                        cx.notify();
                    });
                })
                .into_any_element();
            col = col.child(header);
            if collapsed {
                continue;
            }
            // 每项目组默认只列前 TREE_GROUP_PAGE(5) 条;点「展开更多」后该组
            // 显示全量(状态按 group path 记在 chat.tree_expanded_groups)。
            let expanded_more = self.chat.tree_expanded_groups.contains(&g.path);
            let truncated = count > TREE_GROUP_PAGE && !expanded_more;
            let visible_entries: Vec<&right_panel::ChatTreeEntry> = if truncated {
                g.entries.iter().take(TREE_GROUP_PAGE).collect()
            } else {
                g.entries.iter().collect()
            };
            for e in visible_entries {
                let is_active = !active_key.is_empty() && e.key == active_key;
                let key = e.key.clone();
                let title = if e.title.is_empty() {
                    SharedString::from(t("New conversation"))
                } else {
                    SharedString::from(clip_display(&e.title, 30))
                };
                let star = self
                    .chat
                    .tree_sessions
                    .iter()
                    .find(|s| s.key == key)
                    .is_some_and(|s| s.favorite);
                let row_e = entity.clone();
                let row = h_flex()
                    .id(SharedString::from(format!("chat-tree-row-{}", key)))
                    .w_full()
                    .px(SPACE_LG)
                    .py(SPACE_XS)
                    .gap(SPACE_XS)
                    .items_center()
                    .when(is_active, |r| r.bg(theme.primary.opacity(0.12)))
                    .hover(|s| s.bg(theme.muted.opacity(0.3)))
                    .rounded(px(4.))
                    .child(
                        div()
                            .text_size(FONT_CAPTION)
                            .text_color(if is_active {
                                theme.primary
                            } else {
                                theme.foreground
                            })
                            .child(format!("{}{}", if star { "☆ " } else { "" }, title)),
                    )
                    .on_click(move |_, window, cx| {
                        row_e.update(cx, |this: &mut Workbench, cx| {
                            this.open_sidebar_session_in_chat(key.clone(), window, cx);
                        });
                    })
                    .into_any_element();
                col = col.child(row);
            }
            if truncated {
                // 超出 5 条:底部「展开更多 (剩余数)」,点开后该组显示全量。
                let remaining = count - TREE_GROUP_PAGE;
                let more_label: SharedString =
                    format!("{} ({})", t("Show more"), remaining).into();
                let more_path = g.path.clone();
                let more_e = entity.clone();
                let more_row = h_flex()
                    .id(SharedString::from(format!("chat-tree-more-{}", g.path)))
                    .w_full()
                    .px(SPACE_LG)
                    .py(SPACE_XS)
                    .items_center()
                    .hover(|s| s.bg(theme.muted.opacity(0.3)))
                    .rounded(px(4.))
                    .child(
                        div()
                            .text_size(FONT_CAPTION)
                            .text_color(muted)
                            .child(more_label),
                    )
                    .on_click(move |_, _window, cx| {
                        more_e.update(cx, |this: &mut Workbench, cx| {
                            this.chat.tree_expanded_groups.insert(more_path.clone());
                            cx.notify();
                        });
                    })
                    .into_any_element();
                col = col.child(more_row);
            }
        }
        col.into_any_element()
    }

    /// header = 工具条(Agent/模型/设置/清空) + 下面一行多会话标签。
    fn render_chat_header(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();

        // Agent 下拉:切换当前会话 agent,并反向联动左侧筛选高亮
        let current_agent = self.chat.set.active().agent;
        let entity = cx.entity().downgrade();
        let agent_dd = Button::new("chat-agent-dd")
            .small()
            .outline()
            .rounded(RADIUS_BUTTON)
            .label(current_agent.display_name())
            .icon(icon("icons/chevron-down.svg").with_size(zpx(13.)))
            .dropdown_menu(move |menu, _, _| {
                let mut m = menu.min_w(zpx(200.));
                for a in AgentId::ALL {
                    let e = entity.clone();
                    m = m.item(
                        PopupMenuItem::new(a.display_name())
                            .checked(current_agent == a)
                            .on_click(move |_, _, cx| {
                                e.update(cx, |this: &mut Workbench, cx| {
                                    this.chat.set.active_mut().agent = a;
                                    this.selected_agent = Some(a);
                                    this.chat.persist();
                                    cx.notify();
                                })
                                .ok();
                            }),
                    );
                }
                m
            });

        // 模型下拉:按内置/自定义分组,每项带消耗速率(credit_rate),切换当前会话模型。
        // 分组信息来自 core 的 ModelPreset.group;倍率来自网关 /v1/models 的真实
        // credit_rate,未知显示占位符,绝不编造。
        let current_model = self.chat.set.active().model_ix;
        #[derive(Clone)]
        struct Row {
            label: String,
            rate: String,
            group: String,
            ix: usize,
        }
        let rows: Vec<Row> = self
            .chat
            .models
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let group = if p.group.is_empty() {
                    // 旧持久化数据无 group:按 custom 推断
                    if p.custom { "custom" } else { "builtin" }.to_string()
                } else {
                    p.group.clone()
                };
                Row {
                    label: p.label.clone(),
                    rate: p.credit_rate.clone(),
                    group,
                    ix: i,
                }
            })
            .collect();
        let entity2 = cx.entity().downgrade();
        let entity3 = cx.entity().downgrade();
        let model_dd = Button::new("chat-model-dd")
            .small()
            .outline()
            .rounded(RADIUS_BUTTON)
            .label(self.chat.preset().label.clone())
            .icon(icon("icons/chevron-down.svg").with_size(zpx(13.)))
            .dropdown_menu(move |menu, _, _| {
                // 71+ 项:限高并开启滚动,避免下拉顶出窗口、底部被截断。
                let mut m = menu.min_w(zpx(280.)).scrollable(true).max_h(zpx(420.));
                let mut last_key = String::new();
                for row in &rows {
                    // 两组:接入内网官方 / 本地(自定义)。用户新增的自定义模型
                    // 与 custom-local:* 都归到 custom,不再有单独的「自定义连接」。
                    let key = match row.group.as_str() {
                        "official" => "official",
                        _ => "custom",
                    };
                    if key != last_key {
                        if !last_key.is_empty() {
                            m = m.separator();
                        }
                        let title: SharedString = if key == "official" {
                            t("Intranet models")
                        } else {
                            t("Local models")
                        }
                        .into();
                        m = m.item(PopupMenuItem::element(move |_, cx| {
                            div()
                                .px(SPACE_SM)
                                .text_size(FONT_CAPTION)
                                .font_semibold()
                                .text_color(cx.theme().muted_foreground)
                                .child(title.clone())
                        }));
                        last_key = key.to_string();
                    }
                    let e = entity2.clone();
                    let ix = row.ix;
                    let rate = if row.rate.is_empty() {
                        "—".to_string()
                    } else {
                        row.rate.clone()
                    };
                    // 倍率拼进 label 右侧,避免依赖菜单项右侧布局 API
                    let label = format!("{}   {}", row.label, rate);
                    m = m.item(
                        PopupMenuItem::new(label)
                            .checked(current_model == ix)
                            .on_click(move |_, _, cx| {
                                e.update(cx, |this: &mut Workbench, cx| {
                                    let s = this.chat.set.active_mut();
                                    s.model_ix = ix;
                                    s.error = None;
                                    this.chat.persist();
                                    cx.notify();
                                })
                                .ok();
                            }),
                    );
                }
                // 「+ 添加自定义模型…」:弹出一个紧凑表单,填 4 项后点 Add 即新增
                // 一个本地(自定义)模型。菜单项点击会关闭菜单,故用独立弹窗承接。
                m = m.separator();
                let e3 = entity3.clone();
                m = m.item(PopupMenuItem::new(t("+ Add custom model…")).on_click(
                    move |_, window, cx| {
                        e3.update(cx, |this: &mut Workbench, cx| {
                            this.open_add_model_dialog(window, cx);
                        })
                        .ok();
                    },
                ));
                m
            });

        // + 新建会话:原多会话标签栏的 [+] 能力,收进单横条顶栏。
        let new_btn = Button::new("chat-new-tab")
            .ghost()
            .small()
            .rounded(RADIUS_BUTTON)
            .label("+")
            .tooltip(t("New conversation"))
            .on_click(cx.listener(|this, _, window, cx| this.chat.add_session(window, cx)));

        // 阶段 2b / B2:顶栏「项目 / 当前会话」面包屑,点开分组树(懒加载)。
        // 项目段派生自当前会话(决策 6),不独立选择;会话段是当前窗口标题。
        let active = self.chat.set.active();
        let project_label = if active.source_project_name.is_empty() {
            t("Unknown project").to_string()
        } else {
            clip_display(&active.source_project_name, 18)
        };
        let conv_title = if active.title.is_empty() {
            t("New conversation").to_string()
        } else {
            clip_display(&active.title, 24)
        };
        let crumb_label: SharedString = format!("{project_label} / {conv_title}").into();
        let prep_entity = cx.entity();
        let content_entity = cx.entity();
        let crumb = Popover::new("chat-breadcrumb")
            .anchor(gpui::Anchor::TopLeft)
            .trigger(
                Button::new("chat-conv-dd")
                    .small()
                    .outline()
                    .rounded(RADIUS_BUTTON)
                    .label(crumb_label)
                    .icon(icon("icons/chevron-down.svg").with_size(zpx(13.))),
            )
            .on_open_change(move |open, _window, cx| {
                if *open {
                    prep_entity.update(cx, |this: &mut Workbench, cx| {
                        this.prepare_chat_tree(cx);
                    });
                }
            })
            .content(move |_, _window, cx| {
                let this = content_entity.read(cx);
                this.render_chat_tree_body(&content_entity, cx)
            });

        // [⋯] 页面导航(决策 13 方案 A):聊天页没有侧栏,页面切换入口收进这里。
        // 走现有 show_page / open_settings / toggle_cleanup,其他页面侧栏照旧。
        // 阶段 5d:当前会话操作分组;远程会话不出现删除(hos t 非空判断放回调内)。
        let nav_entity = cx.entity().downgrade();
        let has_source_key = self.chat.set.active().source_key.is_some();
        let nav_menu = Button::new("chat-page-nav")
            .ghost()
            .small()
            .rounded(RADIUS_BUTTON)
            .icon(icon("icons/more-horizontal.svg").with_size(zpx(14.)))
            .tooltip(t("Navigate"))
            .dropdown_menu(move |menu, _, _| {
                let mut m = menu.min_w(zpx(200.));
                // 阶段 6:整页导航项已退场——功能页都是右区模式,
                // 切会话只走顶栏面包屑,不再跳整页。
                m = m
                    .item({
                        let e = nav_entity.clone();
                        PopupMenuItem::new(t("Clean Up Sessions")).on_click(move |_, window, cx| {
                            e.update(cx, |this: &mut Workbench, cx| {
                                this.set_right_mode(
                                    right_panel::RightPanelMode::Cleanup,
                                    window,
                                    cx,
                                )
                            })
                            .ok();
                        })
                    })
                    .separator()
                    // ── 阶段 5d / 决策 23:当前会话操作(详情页取消后,头部菜单
                    // 里聊天里没有的操作挪进顶栏 [⋯])。远程会话不出现删除。
                    .item({
                        let e = nav_entity.clone();
                        PopupMenuItem::new(t("Export as Markdown")).on_click(
                            move |_, window, cx| {
                                e.update(cx, |this: &mut Workbench, cx| {
                                    this.run_chat_detail_action(window, cx, |t, w, c| {
                                        t.do_export(w, c)
                                    });
                                })
                                .ok();
                            },
                        )
                    })
                    .item({
                        let e = nav_entity.clone();
                        PopupMenuItem::new(t("Show in File Manager")).on_click(
                            move |_, window, cx| {
                                e.update(cx, |this: &mut Workbench, cx| {
                                    this.run_chat_detail_action(window, cx, |t, _, _| {
                                        if let Some(d) = &t.detail {
                                            terminal::reveal_in_file_manager(&d.meta.file_path);
                                        }
                                    });
                                })
                                .ok();
                            },
                        )
                    })
                    .item({
                        let e = nav_entity.clone();
                        PopupMenuItem::new(t("Bind project")).on_click(move |_, window, cx| {
                            e.update(cx, |this: &mut Workbench, cx| {
                                this.open_chat_bind_dialog(window, cx)
                            })
                            .ok();
                        })
                    })
                    .item({
                        let e = nav_entity.clone();
                        PopupMenuItem::new(t("Copy absolute path")).on_click(
                            move |_, _, cx| {
                                e.update(cx, |this: &mut Workbench, cx| {
                                    let path = this
                                        .chat
                                        .set
                                        .active()
                                        .source_project_path
                                        .clone();
                                    cx.write_to_clipboard(ClipboardItem::new_string(path));
                                })
                                .ok();
                            },
                        )
                    })
                    .item({
                        let e = nav_entity.clone();
                        PopupMenuItem::new(t(" Copy Session ID")).on_click(move |_, _, cx| {
                            e.update(cx, |this: &mut Workbench, cx| {
                                let key = this
                                    .chat
                                    .set
                                    .active()
                                    .source_key
                                    .clone()
                                    .unwrap_or_default();
                                cx.write_to_clipboard(ClipboardItem::new_string(key));
                            })
                            .ok();
                        })
                    })
                    .item({
                        let e = nav_entity.clone();
                        PopupMenuItem::new(t(" Copy Handoff")).on_click(move |_, _, cx| {
                            e.update(cx, |this: &mut Workbench, cx| {
                                let s = this.chat.set.active();
                                let key = s.source_key.clone().unwrap_or_default();
                                let title = s.title.clone();
                                let cli = hindsight_core::mcp::sibling_file("hindsight-cli");
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    hindsight_core::cli::handoff_text(
                                        &key,
                                        &title,
                                        cli.as_deref(),
                                    ),
                                ));
                            })
                            .ok();
                        })
                    })
                    .item({
                        let e = nav_entity.clone();
                        PopupMenuItem::new(t("Star")).on_click(move |_, window, cx| {
                            e.update(cx, |this: &mut Workbench, cx| {
                                this.run_chat_detail_action(window, cx, |t, w, c| {
                                    t.toggle_flag(false, w, c)
                                });
                            })
                            .ok();
                        })
                    })
                    .when(has_source_key, |menu| {
                        menu.item({
                            let e = nav_entity.clone();
                            PopupMenuItem::new(t("Move to Trash"))
                                .on_click(move |_, window, cx| {
                                    e.update(cx, |this: &mut Workbench, cx| {
                                        this.run_chat_detail_action(window, cx, |t, w, c| {
                                            t.confirm_delete(w, c)
                                        });
                                    })
                                    .ok();
                                })
                        })
                    })
                    .separator()
                    .item({
                        let e = nav_entity.clone();
                        PopupMenuItem::new(t("Settings")).on_click(move |_, _, cx| {
                            e.update(cx, |this: &mut Workbench, cx| this.open_settings(cx))
                                .ok();
                        })
                    });
                m
            });

        let toolbar = h_flex()
            .w_full()
            .flex_shrink_0()
            .items_center()
            .gap(SPACE_SM)
            .px(SPACE_LG)
            .py(SPACE_SM)
            .bg(theme.background)
            .border_b_1()
            .border_color(theme.border)
            .child(new_btn)
            .child(agent_dd)
            .child(model_dd)
            .child(crumb)
            // 空白占位兼任窗口拖拽区:只让空白处可拖窗,不盖住两侧按钮——
            // 整行挂 Drag 会回 HTCAPTION 吞掉里面所有按钮点击(踩坑 #65)。
            // flex_1 只给宽度:父容器 items_center() 按内容定高,空 div 不给
            // 显式 .h(...) 会塌成 0 高、整片空白没有拖拽热区(用户 2026-11-20
            // 报「顶栏中间空白拖不动」)。给到与窗口按钮同高的 28px。
            //
            // 拖窗抑制文本拖选(用户 2026-11-23 报「拖整个窗口再移到聊天正文
            // 会触发拖动选中」):gpui-component 的窗口级文本选择层监听全局
            // MouseDown,无人抑制时会在按下点 begin_in_window 起一次拖选;
            // 系统拖窗(HTCAPTION)期间光标扫过正文,选择被一路拉蓝。显式
            // suppress_text_selection 让这次按下不启动窗口级拖选。只设标志,
            // 绝不 stop_propagation / prevent_default——否则 NC 鼠标事件被
            // GPUI 判为 handled,不再交回 DefWindowProc,窗口就拖不动了。
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(zpx(28.))
                    .window_control_area(WindowControlArea::Drag)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        gpui_component::GlobalState::suppress_text_selection(cx);
                    }),
            )
            .children(self.render_chat_project_controls(cx))
            .child(
                Button::new("chat-settings")
                    .ghost()
                    .small()
                    .rounded(RADIUS_BUTTON)
                    .icon(icon("icons/sliders-horizontal.svg").with_size(zpx(14.)))
                    .tooltip(t("Connection settings"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.chat.settings_open = !this.chat.settings_open;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("chat-clear")
                    .ghost()
                    .small()
                    .rounded(RADIUS_BUTTON)
                    .icon(icon("icons/trash-2.svg").with_size(zpx(14.)))
                    .tooltip(t("Clear conversation"))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.chat.clear_active(window, cx)),
                    ),
            )
            .child(nav_menu)
                    .child(
                // 自绘窗口控制按钮:系统 caption 已隐藏(appears_transparent),
                // 这条工具栏兼任标题栏。Windows 靠 window_control_area 映射成
                // 系统热区(HTMINBUTTON/HTMAXBUTTON/HTCLOSE),点击交给系统;
                // 其它平台用 on_click 兜底。按钮热区与中间空白 Drag 并存。
                h_flex()
                    .id("chat-window-controls")
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(2.))
                    .child(Self::window_ctrl_button(
                        "chat-win-min", "icons/window-minimize.svg",
                        WindowControlArea::Min, cx,
                    ))
                    .child(Self::window_ctrl_button(
                        "chat-win-max", "icons/window-maximize.svg",
                        WindowControlArea::Max, cx,
                    ))
                    .child(Self::window_ctrl_button(
                        "chat-win-close", "icons/window-close.svg",
                        WindowControlArea::Close, cx,
                    )),
            );

        // 单横条:顶栏只有一行,不再挂 render_chat_tabs 那行多会话标签。
        toolbar.into_any_element()
    }

    /// 自绘窗口控制按钮(工具栏兼任标题栏时用)。Windows 的原生 caption 已隐藏,
    /// `window_control_area` 把本按钮映射成系统热区(HTMINBUTTON/HTMAXBUTTON/
    /// HTCLOSE),点击由系统处理;其它平台用 on_click 兜底调用窗口 API。
    fn window_ctrl_button(
        id: &'static str,
        icon_path: &'static str,
        area: WindowControlArea,
        cx: &App,
    ) -> impl IntoElement {
        let fg = cx.theme().foreground;
        let hover_bg = cx.theme().muted.opacity(0.4);
        let is_windows = cfg!(target_os = "windows");
        div()
            .id(SharedString::from(id))
            .flex()
            .items_center()
            .justify_center()
            .w(zpx(34.))
            .h(zpx(28.))
            .rounded(px(4.))
            .text_color(fg)
            .hover(move |s| s.bg(hover_bg))
            .when(is_windows, |this| this.window_control_area(area))
            .when(!is_windows, |this| {
                this.on_click(move |_, window, cx| match area {
                    WindowControlArea::Min => window.minimize_window(),
                    WindowControlArea::Max => window.zoom_window(),
                    WindowControlArea::Close => crate::main_window::close(window, cx),
                    _ => {}
                })
            })
            .child(icon(icon_path).with_size(zpx(13.)))
    }

    fn render_chat_messages(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let session = self.chat.set.active();
        let layout_key = chat_layout_key(
            theme.mode.is_dark(),
            crate::ui_zoom::percent(),
            f32::from(self.viewport_width),
        );
        // 阶段 2(消息流虚拟化):滚动体系从 ScrollHandle 切到 ListState 自带。
        // 外层仍是定高 flex(flex_1 + min_h_0 + w_full),id 带 session_id +
        // layout_key:每会话独立 element state,切页签不复用上一会话的滚动态;
        // 宽度/主题/缩放变化换 id 让列表重新测量,避免 TextView 复用旧行高叠显。
        let mut col = v_flex()
            .id(SharedString::from(format!(
                "chat-messages-{}-{layout_key}",
                session.id
            )))
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            // 不加不透明 bg:滚动区是 header 的兄弟且后绘制,加 bg 一旦 bounds
            // 与 header 重叠会盖没工具条;list 用 content_mask 裁剪自身内容。
            .p(SPACE_LG);

        if session.messages.is_empty() {
            col = col.child(
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap(SPACE_SM)
                    .child(
                        icon("icons/message-square.svg")
                            .with_size(zpx(32.))
                            .text_color(theme.muted_foreground.opacity(0.5)),
                    )
                    .child(
                        div()
                            .text_size(FONT_CAPTION)
                            .text_color(theme.muted_foreground)
                            .child(t("Start a conversation. Pick an agent and a model above.")),
                    ),
            );
        } else {
            let list = self.chat.active_list().clone();
            // 渲染对账:只增量 splice 尾部,保留已测行高与滚动锚点。
            // 整段 splice(0..old,new)会把落在段内的滚动锚点归零、每来一个
            // 流式片段都跳一次;追加/清空都只动尾部,follow-tail 自然滚到底。
            let old = list.item_count();
            let new = session.messages.len();
            if new > old {
                list.splice(old..old, new - old);
            } else if old > new {
                list.splice(new..old, 0);
            }
            // 闭包只拿到 ix:其余按 session_id 定位会话(切会话后容器 id 换、
            // 闭包随子树重建并捕获新的 session_id,不依赖 active() 的时序)。
            let entity = cx.entity().downgrade();
            let session_id = session.id;
            let host = session.source_host.clone();
            let project_path = session.source_project_path.clone();
            let lk = layout_key.clone();
            let msg_list = gpui::list(list.clone(), move |ix, _window, cx| {
                let Some(e) = entity.upgrade() else {
                    return div().into_any_element();
                };
                e.update(cx, |this, cx| {
                    let Some(si) = this.chat.set.index_of(session_id) else {
                        return div().into_any_element();
                    };
                    let Some(m) = this.chat.set.sessions[si].messages.get(ix) else {
                        return div().into_any_element();
                    };
                    // 每行自带底部间距(list item 之间默认无 gap),复刻原
                    // v_flex().gap(SPACE_MD) 的观感。
                    div()
                        .w_full()
                        .pb(SPACE_MD)
                        .child(this.chat_bubble(
                            session_id, ix, m, &host, &project_path, &lk, cx,
                        ))
                        .into_any_element()
                })
            })
            .size_full();
            // 与详情页 render_detail 同款:外层 flex 容器定高,list 用 size_full
            // 撑满,滚动条挂外层(ListState 自带体系)。relative 让滚动条叠在
            // 列表右侧而不挤占内容宽度。
            col = col.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .relative()
                    .child(msg_list)
                    .vertical_scrollbar(&list),
            );
            if session.sending {
                col = col.child(
                    h_flex()
                        .flex_shrink_0()
                        .gap(SPACE_SM)
                        .items_center()
                        .text_size(FONT_LABEL)
                        .text_color(theme.muted_foreground)
                        .child(Spinner::new().small())
                        .child(t("Thinking…")),
                );
            }
        }
        if let Some(err) = &session.error {
            col = col.child(
                div()
                    .flex_shrink_0()
                    .w_full()
                    .px(SPACE_MD)
                    .py(SPACE_SM)
                    .rounded(RADIUS_BUTTON)
                    .bg(theme.danger.opacity(0.1))
                    .text_size(FONT_LABEL)
                    .text_color(theme.danger)
                    .child(err.clone()),
            );
        }
        col.into_any_element()
    }

    /// 聊天正文 / 工具输出里点文件链接的统一落点。优先在应用内打开右侧项目
    /// 上下文抽屉并切到 Preview(替代系统文件管理器);外链、远程、目录、不存在
    /// 的路径回退到 `open_session_href` 的原有行为,详情页不受影响。
    fn handle_chat_link_click(
        entity: &Entity<Workbench>,
        href: &str,
        remote: bool,
        project_path: &str,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        let Some(path) = crate::markdown_links::chat_file_path(href, remote, project_path) else {
            crate::markdown_links::open_session_href(href, remote, project_path, window, cx);
            return;
        };
        // 阶段 15:命中本机文件后尝试应用内预览。open_chat_file 返回 false
        // (项目外绝对路径 / 无项目归属 / 项目不可用)时回退到原有系统行为:
        // 文件管理器打开 / 外链 / 远程提示,不再「点了没反应」。
        let handled = entity.update(cx, |this, cx| {
            this.open_chat_file(path, ContextTab::Preview, window, cx)
        });
        if !handled {
            crate::markdown_links::open_session_href(href, remote, project_path, window, cx);
        }
    }

    /// 助手 Markdown 正文的链接回调:只放行左键/中键/键盘激活,点击走应用内打开。
    fn chat_linked_view(
        view: TextView,
        host: &str,
        project_path: &str,
        entity: Entity<Workbench>,
    ) -> TextView {
        let remote = !host.is_empty();
        let project = project_path.to_string();
        view.on_link_click(move |href, event, window, cx| {
            let activate = match event {
                gpui::ClickEvent::Mouse(click) => matches!(
                    click.up.button,
                    gpui::MouseButton::Left | gpui::MouseButton::Middle
                ),
                gpui::ClickEvent::Keyboard(_) => true,
                gpui::ClickEvent::Touch(click) => !click.long_press,
            };
            if !activate {
                return;
            }
            Self::handle_chat_link_click(&entity, href, remote, &project, window, cx);
        })
    }

    fn chat_bubble(
        &self,
        session_id: u64,
        i: usize,
        m: &ChatMessage,
        host: &str,
        project_path: &str,
        layout_key: &str,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        // 工具过程(思考/命令调用/命令输出):全宽等宽卡片,和普通对话气泡区分开,
        // 让"命令执行输出"在聊天窗口里一眼可见、可复制。
        if m.kind == ChatMessageKind::Tool {
            let mut tool_card = v_flex()
                .w_full()
                .px(SPACE_MD)
                .py(SPACE_SM)
                .rounded(RADIUS_KBD)
                .bg(theme.muted.opacity(0.25))
                .border_1()
                .border_color(theme.border)
                .gap(zpx(4.))
                .child(
                    div()
                        .text_size(FONT_CAPTION)
                        .font_semibold()
                        .text_color(theme.muted_foreground)
                        .child(t("Tool output")),
                )
                .child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(FONT_CAPTION)
                        .text_color(theme.foreground)
                        .child(m.content.clone()),
                );
            // 工具输出里的裸路径做成可点 chip：正文保持纯文本，不把命令输出
            // 丢给 Markdown 解析器（`#`、缩进等会被当成语法）。
            let chips = crate::markdown_links::session_path_chips(&m.content, 6);
            if !chips.is_empty() {
                let remote = !host.is_empty();
                let project = project_path.to_string();
                let link_entity = cx.entity().clone();
                tool_card = tool_card.child(h_flex().flex_wrap().gap(zpx(4.)).children(
                    chips.into_iter().enumerate().map(|(j, (label, href))| {
                        let p = project.clone();
                        let entity = link_entity.clone();
                        div()
                            .id(SharedString::from(format!(
                                "chat-tool-path-{session_id}-{i}-{j}-{layout_key}"
                            )))
                            .px(zpx(6.))
                            .py(zpx(2.))
                            .rounded(RADIUS_BADGE)
                            .bg(theme.muted.opacity(0.6))
                            .text_size(FONT_CAPTION)
                            .text_color(theme.foreground)
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.secondary_hover))
                            .on_click(move |_, window, cx| {
                                Self::handle_chat_link_click(
                                    &entity, &href, remote, &p, window, cx,
                                );
                            })
                            .child(label)
                    }),
                ));
            }
            return h_flex().w_full().child(tool_card).into_any_element();
        }
        let is_user = m.role == ChatRole::User;
        let bubble_bg = if is_user {
            theme.primary.opacity(0.12)
        } else {
            theme.muted.opacity(0.5)
        };
        let content: AnyElement = if is_user {
            chat_user_content(m.content.clone().into(), theme.foreground)
        } else {
            let view = TextView::markdown(
                SharedString::from(format!("chat-msg-{session_id}-{i}-{layout_key}")),
                crate::markdown_links::linkify_shared(m.content.clone().into()),
            )
            .selectable(true);
            // 聊天页正文链接应用内打开(右侧项目上下文抽屉 Preview);外链/远程/
            // 目录仍回退系统行为。TextView 不支持行内 chip,链接走 Markdown 渲染。
            // 外层给一个确定宽度的容器:TextView 按内容固有宽度测量行高,长段落
            // 不被约束时会按错误的行数排版,渲染出来就与相邻行叠显。
            div()
                .w_full()
                .min_w_0()
                .child(Self::chat_linked_view(
                    view,
                    host,
                    project_path,
                    cx.entity().clone(),
                ))
                .into_any_element()
        };
        let bubble = v_flex()
            .id(SharedString::from(format!(
                "chat-bubble-{session_id}-{i}-{layout_key}"
            )))
            .max_w(relative(0.85))
            .min_w_0()
            .px(SPACE_MD)
            .py(SPACE_SM)
            .rounded(RADIUS_KBD)
            .bg(bubble_bg)
            .child(content);
        h_flex()
            .w_full()
            .when(is_user, |row| row.justify_end())
            .when(!is_user, |row| row.justify_start())
            .child(bubble)
            .into_any_element()
    }

    fn render_chat_input(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let sending = self.chat.set.active().sending;
        let input = self.chat.inputs.message.clone();
        v_flex()
            .w_full()
            .flex_shrink_0()
            .bg(theme.background)
            .px(SPACE_LG)
            .py(SPACE_MD)
            .gap(SPACE_SM)
            .border_t_1()
            .border_color(theme.border)
            .when(self.chat.settings_open, |col| {
                col.child(self.render_chat_settings(cx))
            })
            .child(
                h_flex()
                    .w_full()
                    .gap(SPACE_SM)
                    .items_end()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&input).appearance(false)),
                    )
                    .child(
                        Button::new("chat-send")
                            .primary()
                            .small()
                            .rounded(RADIUS_BUTTON)
                            .label(t("Send"))
                            .disabled(sending)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.send_chat(window, cx)),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// 连接设置 + 模型管理:三格连接覆盖 + 自动发现开关 + 添加自定义模型 +
    /// 网关 /v1/models 刷新 + 可删除的模型库列表。
    fn render_chat_settings(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (model, url, _) = self.chat.effective();
        let preset = self.chat.preset();
        let key_hint: SharedString = if !self.chat.connection.api_key.is_empty() {
            t("Using a custom API key.").into()
        } else if !preset.api_key.is_empty() {
            t("Using the model's built-in API key.").into()
        } else if !preset.key_env.is_empty() {
            crate::tf!(
                "API key is read from {} in the environment.",
                preset.key_env.clone()
            )
            .into()
        } else {
            t("No API key needed for this endpoint.").into()
        };
        v_flex()
            .w_full()
            .gap(SPACE_SM)
            .px(SPACE_MD)
            .py(SPACE_SM)
            .rounded(RADIUS_BUTTON)
            .bg(theme.muted.opacity(0.4))
            .text_size(FONT_LABEL)
            .child(
                div()
                    .font_semibold()
                    .text_color(theme.foreground)
                    .child(t("Connection settings")),
            )
            .child(self.setting_row(cx, t("Base URL"), &self.chat.inputs.url))
            .child(self.setting_row(cx, t("Model ID"), &self.chat.inputs.model))
            .child(self.setting_row(cx, t("API Key"), &self.chat.inputs.key))
            .child(
                h_flex()
                    .w_full()
                    .gap(SPACE_SM)
                    .items_center()
                    .child(
                        Button::new("chat-save-conn")
                            .primary()
                            .small()
                            .rounded(RADIUS_BUTTON)
                            .label(t("Save connection"))
                            .on_click(cx.listener(|this, _, _, cx| this.chat.apply_connection(cx))),
                    )
                    .child(
                        Button::new("chat-reset-conn")
                            .ghost()
                            .small()
                            .rounded(RADIUS_BUTTON)
                            .label(t("Reset"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.chat.reset_connection(window, cx)
                            })),
                    )
                    .child(div().flex_1()),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(SPACE_SM)
                    .items_center()
                    .child(
                        Button::new("chat-cli-tools")
                            .small()
                            .rounded(RADIUS_BUTTON)
                            .when(self.chat.allow_cli_tools, |b| b.primary())
                            .label(if self.chat.allow_cli_tools {
                                t("CLI tools: ON (commands run)")
                            } else {
                                t("CLI tools: OFF")
                            })
                            .on_click(
                                cx.listener(|this, _, _, cx| this.chat.toggle_allow_cli_tools(cx)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(FONT_CAPTION)
                            .text_color(theme.muted_foreground)
                            .child(t("Show CLI command output in chat")),
                    ),
            )
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    .child(crate::tf!("Endpoint: {}", url)),
            )
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    .child(crate::tf!("Model: {}", model)),
            )
            .child(div().text_color(theme.muted_foreground).child(key_hint))
            // ---- 模型管理 ----
            .child(
                div()
                    .mt(SPACE_SM)
                    .font_semibold()
                    .text_color(theme.foreground)
                    .child(crate::tf!("Models ({})", self.chat.models.len())),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(SPACE_SM)
                    .items_center()
                    .child(
                        Button::new("chat-toggle-discover")
                            .ghost()
                            .small()
                            .rounded(RADIUS_BUTTON)
                            .label(if self.chat.library.auto_discover {
                                t("Agent CLI models: ON")
                            } else {
                                t("Agent CLI models: OFF")
                            })
                            .on_click(
                                cx.listener(|this, _, _, cx| this.chat.toggle_auto_discover(cx)),
                            ),
                    )
                    .child(
                        Button::new("chat-refresh-gateway")
                            .ghost()
                            .small()
                            .rounded(RADIUS_BUTTON)
                            .label(t("Refresh from gateway"))
                            .disabled(self.chat.refreshing_models)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.refresh_gateway_models(cx)),
                            ),
                    )
                    .child(div().flex_1()),
            )
            // 添加自定义模型:独立的四格表单,与上面的连接覆盖互不影响
            .child(
                div()
                    .mt(SPACE_SM)
                    .font_semibold()
                    .text_color(theme.foreground)
                    .child(t("Add model")),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(SPACE_SM)
                    .items_center()
                    .child(
                        div()
                            .w(zpx(72.))
                            .text_color(theme.muted_foreground)
                            .child(t("Display name")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.chat.inputs.new_label).appearance(true)),
                    )
                    .child(
                        div()
                            .w(zpx(72.))
                            .text_color(theme.muted_foreground)
                            .child(t("Model ID")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.chat.inputs.new_id).appearance(true)),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(SPACE_SM)
                    .items_center()
                    .child(
                        div()
                            .w(zpx(72.))
                            .text_color(theme.muted_foreground)
                            .child(t("Base URL")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.chat.inputs.new_url).appearance(true)),
                    )
                    .child(
                        div()
                            .w(zpx(72.))
                            .text_color(theme.muted_foreground)
                            .child(t("API Key")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.chat.inputs.new_key).appearance(true)),
                    )
                    .child(
                        Button::new("chat-add-model")
                            .small()
                            .rounded(RADIUS_BUTTON)
                            .label(t("Add"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                let _ = this.chat.add_custom_model(window, cx);
                            })),
                    ),
            )
            .child(self.render_model_library(cx))
            .when(self.chat.connection_error.is_some(), |col| {
                let err = self.chat.connection_error.clone().unwrap_or_default();
                col.child(
                    div()
                        .w_full()
                        .px(SPACE_MD)
                        .py(SPACE_SM)
                        .rounded(RADIUS_BUTTON)
                        .bg(theme.danger.opacity(0.1))
                        .text_color(theme.danger)
                        .child(err),
                )
            })
            .into_any_element()
    }

    /// 可删除的模型库列表(只列 custom 档位,内置/自动发现不可删)。
    fn render_model_library(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mut col = v_flex()
            .w_full()
            .gap(zpx(2.))
            .max_h(zpx(120.))
            .overflow_y_scrollbar();
        for (ix, m) in self.chat.models.iter().enumerate() {
            if !m.custom {
                continue;
            }
            col = col.child(
                h_flex()
                    .w_full()
                    .gap(SPACE_SM)
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(theme.muted_foreground)
                            .child(m.label.clone()),
                    )
                    .child(
                        Button::new(SharedString::from(format!("chat-del-model-{ix}")))
                            .ghost()
                            .small()
                            .rounded(RADIUS_BUTTON)
                            .label("×")
                            .tooltip(t("Remove model"))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.chat.remove_model(ix, cx)),
                            ),
                    ),
            );
        }
        col.into_any_element()
    }

    /// 设置面板的一行:左标签 + 右输入框。
    fn setting_row(
        &self,
        cx: &Context<Self>,
        label: &'static str,
        input: &Entity<InputState>,
    ) -> AnyElement {
        h_flex()
            .w_full()
            .gap(SPACE_SM)
            .items_center()
            .child(
                div()
                    .w(zpx(72.))
                    .text_color(cx.theme().muted_foreground)
                    .child(label),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(input).appearance(true)),
            )
            .into_any_element()
    }

    /// 「从网关刷新」:用连接设置里的 base_url/key GET `{base_url}/models`,
    /// 在独立系统线程里跑(不能进 GPUI 异步 executor),结果回传后并入下拉。
    fn refresh_gateway_models(&mut self, cx: &mut Context<Workbench>) {
        let base_url = self.chat.inputs.url.read(cx).value().trim().to_string();
        let api_key = self.chat.inputs.key.read(cx).value().to_string();
        if base_url.is_empty() {
            self.chat.connection_error = Some(t("Set a Base URL first.").to_string());
            cx.notify();
            return;
        }
        if let Err(e) = chat::validate_base_url(&base_url) {
            self.chat.connection_error = Some(base_url_error_message(e));
            cx.notify();
            return;
        }
        self.chat.refreshing_models = true;
        self.chat.connection_error = None;
        let (tx, rx) = oneshot::channel();
        std::thread::spawn(move || {
            let _ = tx.send(chat::fetch_openai_models(&base_url, &api_key));
        });
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or(Err("discover task dropped".to_string()));
            this.update(cx, |this, cx| match result {
                Ok(models) => {
                    let n = models.len();
                    this.chat.apply_gateway_models(models, cx);
                    if n == 0 {
                        this.chat.connection_error =
                            Some(t("No models returned by the gateway.").to_string());
                        cx.notify();
                    }
                }
                Err(e) => {
                    this.chat.refreshing_models = false;
                    this.chat.connection_error = Some(e);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn send_chat(&mut self, window: &mut Window, cx: &mut Context<Workbench>) {
        let Some(job) = self.chat.prepare_send(window, cx) else {
            return;
        };
        if job.via_cli {
            self.send_cli_stream(job, cx);
        } else {
            self.send_http(job, cx);
        }
    }

    /// HTTP 直连通道(自定义 endpoint 兜底):一次性请求,oneshot 回传结果。
    fn send_http(&mut self, job: SendJob, cx: &mut Context<Workbench>) {
        let (gen, session_id) = (job.generation, job.session_id);
        let (tx, rx) = oneshot::channel();
        std::thread::spawn(move || {
            let _ = tx.send(do_send(job));
        });
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or(Err("send task dropped".to_string()));
            this.update(cx, |this, cx| {
                let Some(s) = this.chat.set.get_mut(session_id) else {
                    return;
                };
                if s.generation != gen {
                    return;
                }
                s.sending = false;
                match result {
                    Ok(outcome) => {
                        if let Some(sid) = outcome.cli_session_id {
                            if !sid.is_empty() {
                                s.cli_session_id = Some(sid);
                            }
                        }
                        s.messages.push(ChatMessage {
                            role: ChatRole::Assistant,
                            content: outcome.reply,
                            timestamp: chrono::Utc::now().timestamp_millis(),
                            kind: ChatMessageKind::Normal,
                        });
                    }
                    Err(e) => s.error = Some(e),
                }
                this.chat.persist();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// CLI 会话通道:后台线程逐行跑 `codebuddy -p --output-format stream-json`,
    /// 经 std mpsc + futures unbounded 桥接,把思考/命令调用/命令输出/正文
    /// 实时追加到聊天窗口(`CliEvent`),最终一条 Done 收尾并存 session_id。
    fn send_cli_stream(&mut self, job: SendJob, cx: &mut Context<Workbench>) {
        let (gen, session_id) = (job.generation, job.session_id);
        let model_id = job.model_id.clone();
        let resume = job.cli_resume.clone();
        let prompt = job.prompt.clone();
        let allow_tools = job.allow_tools;

        let (std_tx, std_rx) = std::sync::mpsc::channel::<CliEvent>();
        let (utx, mut urx) = futures::channel::mpsc::unbounded::<CliEvent>();
        // 线程 1:跑 CLI 会话,逐行把 stream-json 解析成事件写进 std mpsc
        std::thread::spawn(move || {
            chat::stream_cli_session(&model_id, resume.as_deref(), &prompt, allow_tools, std_tx);
        });
        // 线程 2:std mpsc -> futures unbounded(GPUI async 侧接收)
        std::thread::spawn(move || {
            for ev in std_rx {
                if utx.unbounded_send(ev).is_err() {
                    break; // 接收方已关闭
                }
            }
        });

        cx.spawn(async move |this, cx| {
            let mut saw_text = false;
            let mut final_reply = String::new();
            let mut stale = false;
            while let Some(ev) = urx.next().await {
                let done = matches!(ev, CliEvent::Done { .. });
                this.update(cx, |this, cx| {
                    let Some(s) = this.chat.set.get_mut(session_id) else {
                        stale = true;
                        return;
                    };
                    if s.generation != gen {
                        stale = true; // 过期回复:丢弃,不动新一轮的 sending
                        return;
                    }
                    match ev {
                        CliEvent::Session(sid) => {
                            s.cli_session_id = Some(sid);
                        }
                        CliEvent::Thinking(t) => {
                            push_process(s, format!("[思考] {t}"));
                        }
                        CliEvent::ToolUse { name, input } => {
                            push_process(s, format!("$ [{name}] {input}"));
                        }
                        CliEvent::ToolResult { output, is_error } => {
                            let prefix = if is_error { "[错误] " } else { "[输出] " };
                            push_process(s, format!("{prefix}{output}"));
                        }
                        CliEvent::Text(t) => {
                            saw_text = true;
                            s.messages.push(ChatMessage {
                                role: ChatRole::Assistant,
                                content: t,
                                timestamp: chrono::Utc::now().timestamp_millis(),
                                kind: ChatMessageKind::Normal,
                            });
                        }
                        CliEvent::Done { reply } => {
                            final_reply = reply;
                        }
                    }
                    cx.notify();
                })
                .ok();
                if stale {
                    return;
                }
                if done {
                    break;
                }
            }
            // 收尾:结束 sending;若全程没有 Text 片段(如纯工具/异常),用 Done.reply 补一条。
            this.update(cx, |this, cx| {
                let Some(s) = this.chat.set.get_mut(session_id) else {
                    return;
                };
                if s.generation != gen {
                    return;
                }
                if !saw_text && !final_reply.is_empty() {
                    s.messages.push(ChatMessage {
                        role: ChatRole::Assistant,
                        content: final_reply,
                        timestamp: chrono::Utc::now().timestamp_millis(),
                        kind: ChatMessageKind::Normal,
                    });
                }
                s.sending = false;
                this.chat.persist();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 输入框回车即发送(在 Workbench 构造里订阅 InputEvent)。
    pub(super) fn on_chat_input_event(
        &mut self,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Workbench>,
    ) {
        if matches!(event, InputEvent::PressEnter { .. }) && !self.chat.set.active().sending {
            self.send_chat(window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{assemble_models, discover_models, push_process, ModelLibrary};
    use hindsight_core::chat::{self, ChatMessageKind, ChatRole, ModelPreset, SessionSet};
    use hindsight_core::models::AgentId;

    fn cli_models() -> Vec<ModelPreset> {
        vec![
            ModelPreset {
                label: "claude-opus-5.5".into(),
                id: "claude-opus-5.5".into(),
                group: "official".into(),
                via_cli: true,
                ..Default::default()
            },
            ModelPreset {
                label: "space-bunny".into(),
                id: "custom-local:space-bunny".into(),
                group: "custom".into(),
                via_cli: true,
                ..Default::default()
            },
        ]
    }

    #[test]
    fn assemble_models_cli_ok_only_two_groups_and_defaults_to_cli() {
        let mut lib = ModelLibrary::default();
        // 用户自己新增的一个自定义模型(HTTP 通道)应集成进「本地(自定义)」组
        lib.custom.push(ModelPreset {
            label: "my-ollama".into(),
            id: "qwen".into(),
            group: "".into(),
            custom: true,
            ..Default::default()
        });
        let models = assemble_models(&cli_models(), true, &lib);
        // cli_ok 时不应再有 7 个公网硬编码预设(gpt-4o 等)
        assert!(!models.iter().any(|m| m.id == "gpt-4o"));
        // 不再有单独的「自定义连接」组/Custom 占位(id 空)
        assert!(!models.iter().any(|m| m.id.is_empty()));
        assert!(!models
            .iter()
            .any(|m| m.group == "builtin" || m.group == "connection"));
        // 只有两组:接入内网官方 + 本地(自定义,含 custom-local 与用户新增)
        assert_eq!(models.iter().filter(|m| m.group == "official").count(), 1);
        assert_eq!(models.iter().filter(|m| m.group == "custom").count(), 2);
        assert!(models.iter().filter(|m| m.via_cli).count() >= 2);
        assert!(models.iter().any(|m| m.id == "qwen" && m.group == "custom"));
        // 默认选中首个 CLI 模型
        let ix = chat::default_model_ix(&models);
        assert!(models[ix].via_cli);
    }

    #[test]
    fn assemble_models_fallback_keeps_public_builtins() {
        let lib = ModelLibrary::default();
        let models = assemble_models(&[], false, &lib);
        // 降级(CLI 不可用)时保留完整 builtin 预设(其中含 Custom 占位)
        assert_eq!(models.iter().filter(|m| m.group == "builtin").count(), 7);
        assert_eq!(chat::default_model_ix(&models), 0); // 无 CLI 模型退回 0
    }

    /// 真机集成:跑一次真实的 CLI 发现 + 组装,打印两组分组数量。
    /// 依赖本机 codebuddy CLI;用 `cargo test -p hindsight --bin Hindsight real_discover -- --ignored --nocapture` 手动验证。
    #[test]
    #[ignore = "requires local codebuddy CLI"]
    fn real_discover_assembles_two_groups() {
        let (discovered, cli_ok) = discover_models();
        assert!(cli_ok, "CLI /model 列表应可用");
        let official = discovered.iter().filter(|m| m.group == "official").count();
        let local = discovered.iter().filter(|m| m.group == "custom").count();
        assert!(official > 0 && local > 0);
        let models = assemble_models(&discovered, cli_ok, &ModelLibrary::default());
        println!(
            "real dropdown: official={} local={} total={} default_ix={}",
            official,
            local,
            models.len(),
            chat::default_model_ix(&models)
        );
        assert!(!models
            .iter()
            .any(|m| m.group == "builtin" || m.group == "connection"));
        assert!(!models.iter().any(|m| m.id.is_empty())); // 无 Custom 占位/自定义连接组
        assert!(models[chat::default_model_ix(&models)].via_cli);
        assert!(!models.iter().any(|m| m.id == "gpt-4o")); // 公网硬编码预设已不混入
    }

    #[test]
    fn push_process_builds_tool_kind_message() {
        let mut set = SessionSet::new(AgentId::Codex, 0);
        push_process(set.active_mut(), "$ [Bash] echo OK".into());
        push_process(set.active_mut(), "[输出] Stdout: OK".into());
        let msgs = &set.active().messages;
        assert_eq!(msgs.len(), 2);
        assert!(msgs.iter().all(|m| m.kind == ChatMessageKind::Tool));
        assert!(msgs.iter().all(|m| m.role == ChatRole::Assistant));
        assert!(msgs[0].content.contains("echo OK"));
        assert!(msgs[1].content.contains("Stdout: OK"));
    }

    // ============ 阶段 2a · 单横条顶栏 + Chat 页去侧栏 回归守卫 ============

    /// 守卫(阶段 6 / B4、决策 15):全应用单壳——主 Render 不再挂 224px
    /// 侧栏 / 底部图标条 / 会话列表 / 详情整页,也不再按 Page 分派整页;
    /// 顶栏仍是单横条(不再有第二行多会话标签)。返工 2a:页面导航已从
    /// [⋯] 退场(功能页都是右区模式),故删掉原整页导航项断言。
    #[test]
    fn chat_page_has_no_sidebar_and_single_row_top_bar() {
        let wb = include_str!("../workbench.rs");
        let chat = include_str!("chat.rs");
        // 阶段 6:主 Render 不得再挂侧栏 / 整页
        let sidebar_call = concat!("row.child(self.render_sidebar", "(window, cx)");
        assert!(
            !wb.contains(sidebar_call),
            "阶段6 主 Render 不得再挂 224px 侧栏"
        );
        let list_call = concat!(".child(self.render_session_list", "(cx)");
        assert!(!wb.contains(list_call), "阶段6 主 Render 不得再挂会话列表整页");
        // 单横条:顶栏不得再调用第二行标签栏函数。目标串用 concat! 拆开拼接,
        // 避免守卫自身的字符串字面量让 include_str! 自指命中(否则恒 true)。
        let call = concat!("self.render_chat_tabs", "(cx)");
        assert!(!chat.contains(call), "单横条顶栏不能再挂第二行多会话标签栏");
        let def = concat!("fn render_chat", "_tabs");
        assert!(!chat.contains(def), "多会话标签栏函数应已退场");
        // [⋯] 保留(当前会话操作 + 设置 + 清理模式入口),但页面导航已退场
        assert!(chat.contains("chat-page-nav"), "顶栏须有 [⋯] 菜单按钮");
        assert!(chat.contains("open_settings(cx)"), "[⋯] 须含设置");
        // 阶段 2b 契约:面包屑分组树(懒加载)取代临时会话下拉
        assert!(chat.contains("chat-new-tab"), "顶栏须保留 + 新建会话");
        assert!(chat.contains("chat-breadcrumb"), "顶栏须有面包屑 Popover");
        assert!(
            chat.contains("prepare_chat_tree"),
            "面包屑点开(on_open_change)须触发懒加载"
        );
        assert!(
            chat.contains("group_chat_tree"),
            "分组树须用 group_chat_tree 聚合(已收藏置顶 + 按项目分组)"
        );
        assert!(
            chat.contains("open_sidebar_session_in_chat"),
            "分组树点会话行须加载进左聊天"
        );
    }

    /// 守卫(用户 2026-11-20 反馈):新建统一走顶栏 +,分组树内不再放
    /// 「＋ 新对话 / 关闭对话」两个底部按钮,关闭能力不从分组树触发。
    /// 用 concat! 拆敏感串,避免 include_str! 自指命中让 !contains 恒 false。
    #[test]
    fn breadcrumb_tree_has_no_new_or_close_buttons() {
        let chat = include_str!("chat.rs");
        let new_btn = concat!("chat-tree", "-new");
        let close_btn = concat!("chat-tree", "-close");
        let close_label = concat!("Close", " conversation");
        assert!(!chat.contains(new_btn), "分组树内不再放 新建会话(统一走顶栏 +)");
        assert!(!chat.contains(close_btn), "分组树内不再放 关闭对话 按钮");
        assert!(!chat.contains(close_label), "分组树内不再引用 关闭对话 词条");
        let top_new = concat!("chat-new", "-tab");
        assert!(chat.contains(top_new), "顶栏 + 新建会话仍是唯一新建入口");
        let add_call = concat!("this.chat.add_session", "(window, cx)");
        assert!(chat.contains(add_call), "顶栏 + 仍调用 add_session 新建会话");
    }

    /// 守卫(阶段 6 返工 2a):整页切换已取消,改为「切右区模式往返」——
    /// 文件 → 记忆 → 文件来回切,active 会话与当前 agent 都不能被重置。
    /// 纯逻辑镜像 + 源码契约双保险,避免以后有人在 set_right_mode 里加
    /// `this.chat.set.active_id = 0` 或重建会话集。
    #[test]
    fn mode_round_trip_keeps_active_chat_session() {
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Mode {
            Files,
            Memory,
        }
        struct App {
            mode: Mode,
            active_id: u64,
            agent: Option<u8>,
        }
        impl App {
            fn set_right_mode(&mut self, next: Mode) {
                self.mode = next;
                // 注意:不碰 active_id / agent
            }
        }
        let mut app = App {
            mode: Mode::Files,
            active_id: 7,
            agent: Some(2),
        };
        app.set_right_mode(Mode::Memory);
        assert_eq!(app.mode, Mode::Memory);
        assert_eq!(app.active_id, 7, "切记忆模式不应重置 active 会话");
        assert_eq!(app.agent, Some(2), "切记忆模式不应清 agent");
        app.set_right_mode(Mode::Files);
        assert_eq!(app.mode, Mode::Files);
        assert_eq!(app.active_id, 7, "切回文件模式应保留 active 会话");

        // 源码契约:set_right_mode 内不得写 active_id / 重建会话集
        let chat = include_str!("chat.rs");
        let start = chat.find("fn set_right_mode(").unwrap();
        let end = chat[start..].find("\n    fn ").unwrap_or(1600) + start;
        let body = &chat[start..end];
        assert!(
            !body.contains("active_id =") && !body.contains("SessionSet::new"),
            "set_right_mode 不得重置 chat.set.active_id 或重建会话集(切模式往返须保住当前会话)"
        );
    }

    // ============ 阶段 2b · 面包屑分组树(懒加载) 回归守卫 ============

    /// 守卫(B2 / B2b / 决策 14 / 18):顶栏是「项目 / 会话」面包屑 Popover;点开
    /// 才(on_open_change)触发 prepare_chat_tree 懒加载;查询去掉侧栏 12 条上限;
    /// 切 agent 后按 tree_agent 重查;分组树用 group_chat_tree 且已收藏置顶。
    /// 纯逻辑部分的回归在 right_panel.rs 的 chat_tree_* 测试里。
    #[test]
    fn breadcrumb_tree_lazy_loads_all_sessions_and_starred_first() {
        let chat = include_str!("chat.rs");
        let rp = include_str!("right_panel.rs");
        // 面包屑 = Popover + 打开钩子,不是普通下拉菜单(下拉菜单无法懒加载)
        assert!(chat.contains("chat-breadcrumb"), "顶栏须有面包屑 Popover");
        assert!(
            chat.contains("on_open_change"),
            "点开面包屑须触发 on_open_change 懒加载"
        );
        assert!(
            chat.contains("prepare_chat_tree(cx)"),
            "on_open_change 打开时须调 prepare_chat_tree"
        );
        // 懒加载全量:不受 12 条 / 分页上限,连子会话一起
        assert!(
            chat.contains("filter.limit = i64::MAX"),
            "面包屑查询须去掉 12 条上限(决策 14)"
        );
        assert!(
            chat.contains("filter.roots_only = false"),
            "面包屑查询须取全量(含子会话)"
        );
        // 三级联动:切 agent 后会话列表整体重查
        assert!(
            chat.contains("tree_agent") && chat.contains("self.selected_agent"),
            "切 agent 后须按 tree_agent 重查会话(决策 1 联动)"
        );
        // 分组树:已收藏置顶 + 按项目保序(纯函数在 right_panel.rs)
        assert!(chat.contains("group_chat_tree"), "渲染须复用分组纯函数");
        assert!(rp.contains("pub fn group_chat_tree"), "分组纯函数须存在");
        assert!(
            rp.contains("starred: true"),
            "分组纯函数须有已收藏置顶分组(starred 标记)"
        );
        // 面包屑项目段派生自当前会话,不是独立选择(决策 6)
        assert!(
            chat.contains("source_project_name"),
            "面包屑项目段须派生自当前会话(决策 6)"
        );
        // 顶栏仍单行:没有第二行标签栏
        let call = concat!("self.render_chat_tabs", "(cx)");
        assert!(!chat.contains(call), "顶栏仍是单横条,无第二行标签栏");
    }

    /// 守卫(用户 2026-11-20:系统标题栏与工具栏合并成一条自绘栏,整窗全页统一):
    /// WindowOptions 全平台统一 appears_transparent:true(Windows 后端据此收掉原生
    /// caption),app 自管拖拽;Chat 页由工具栏兼任自绘标题栏(窗口按钮 + Drag),
    /// 其它页面挂 root 全宽自绘 TitleBar;侧栏不再挂 TitleBar(避免双栏/错位);
    /// 设置窗口判定含 Windows 分支。源码级契约,concat! 拆串避免自指恒假。
    #[test]
    fn main_window_uses_unified_client_titlebar() {
        let main = include_str!("../main.rs");
        let wb = include_str!("../workbench.rs");
        let settings = include_str!("../settings.rs");
        let chat = include_str!("chat.rs");
        // ①窗口级:全平台统一 appears_transparent:true,不再有 Windows 专属 false 分支
        assert!(
            main.contains("appears_transparent: true"),
            "主窗口 titlebar 须统一 appears_transparent:true(隐藏原生 caption)"
        );
        assert!(
            !main.contains("appears_transparent: false"),
            "不得再有 appears_transparent:false 的原生 caption 分支"
        );
        assert!(
            main.contains("app_owns_titlebar_drag: true"),
            "自绘标题栏须自管窗口拖拽(app 自绘)"
        );
        // ②阶段 6 单壳:Chat 工具栏是全应用唯一的自绘栏,root 不再按 page
        // 挂独立的全宽 window_titlebar(那会与工具栏叠成双栏)。
        let titlebar_call = concat!("child(self.window_titlebar", "())");
        assert!(
            !wb.contains(titlebar_call),
            "阶段6 主 Render 不得再挂独立 window_titlebar(工具栏已兼任,合成 1 栏)"
        );
        assert!(
            !wb.contains(".child(TitleBar::new().h(WINDOW_TITLEBAR_HEIGHT)"),
            "侧栏内不得再挂 TitleBar(避免与 root 全宽栏成双栏/错位)"
        );
        // ③Chat 工具栏兼任自绘栏:窗口控制按钮 + 中间空白 Drag 热区
        let win_btn = concat!("window_ctrl_", "button");
        let drag = concat!("WindowControlArea::", "Drag");
        assert!(chat.contains(win_btn), "Chat 工具栏须有自绘窗口控制按钮(合并成 1 栏)");
        assert!(chat.contains(drag), "Chat 工具栏中间空白须是窗口拖拽区(自绘标题栏)");
        // ④设置窗口判据:Windows 也挂自绘 TitleBar
        assert!(
            settings.contains("cfg!(target_os = \"windows\")"),
            "设置窗口 show_titlebar 须含 Windows 分支(隐藏原生 caption 后仍有关窗/拖拽面)"
        );
    }

    /// 守卫(用户 2026-11-20:分组树默认展开 / 每项目最多 5 条 / 展开更多 / 弹出层加高):
    /// 面包屑分组树弹出层每个项目组默认展开、只列前 5 条会话;超出 5 条时底部
    /// 有「展开更多 (剩余数)」按钮,点开后该组显示全量;弹出层高度调到能少翻滚。
    /// 用 concat! 拆敏感串避免 include_str! 自指让 !contains 恒假。
    #[test]
    fn breadcrumb_tree_default_expanded_five_per_group() {
        let chat = include_str!("chat.rs");
        // ①每项目组 5 条封顶常量 + take(5) 截断渲染
        assert!(
            chat.contains("TREE_GROUP_PAGE"),
            "分组树须有每项目 5 条封顶常量 TREE_GROUP_PAGE"
        );
        let take5 = concat!("entries.iter().take", "(TREE_GROUP_PAGE");
        assert!(
            chat.contains(take5),
            "每组会话渲染须 take(TREE_GROUP_PAGE) 只列前 5 条"
        );
        // ②「展开更多 (剩余数)」按钮:count - 5 计算剩余条数
        let show_more = concat!("Show ", "more");
        assert!(
            chat.contains(show_more),
            "超出 5 条的组须有「展开更多」按钮(Show more)"
        );
        assert!(
            chat.contains("count - TREE_GROUP_PAGE"),
            "展开更多须显示剩余条数(count - TREE_GROUP_PAGE)"
        );
        // ③per-group 展开更多状态(按项目路径记,点开才全量)
        let expanded = concat!("tree_expanded", "_groups");
        assert!(
            chat.contains(expanded),
            "须有按组记忆的「展开更多」状态字段 tree_expanded_groups"
        );
        // ④弹出层加高:不再是旧的 420
        assert!(
            chat.contains("TREE_POPOVER_H"),
            "弹出层高度须用 TREE_POPOVER_H 常量(已加高,不再写死 420)"
        );
        let old_h = concat!(".max_h(px(420.", "))");
        assert!(
            !chat.contains(old_h),
            "分组树弹出层不得再用旧的 420px 矮高度"
        );
        // ⑤默认展开:折叠判据缺省仍是 false(展开),且不被改成 true
        assert!(
            chat.contains("unwrap_or(false)"),
            "分组树折叠态缺省须仍是 false(默认展开)"
        );
    }

    // ============ 阶段 3 · 左右分栏 + 右区常驻 + 注册表接线 回归守卫 ============

    /// 守卫(阶段 3 / B5、B6、B19、决策 1、19、20):聊天页从「单栏 + 可选
    /// Context 抽屉」换成「左聊天 0.4 + 右功能栏 0.6 常驻」。右区**常驻**,
    /// 不再由 `chat_context_open` 决定显隐;栏头左段遍历六模式注册表;按会话
    /// 状态由 `RightStateBySession` 承载。用 concat! 拆敏感串避免自指。
    #[test]
    fn stage3_chat_uses_persistent_two_column_layout() {
        let chat = include_str!("chat.rs");
        let wb = include_str!("../workbench.rs");
        let rp = include_str!("right_panel.rs");
        // ①新两栏布局函数(左右 0.4/0.6,右栏常驻)
        assert!(
            chat.contains("chat_column_with_right_panel"),
            "阶段3 须有 chat_column_with_right_panel 两栏布局函数"
        );
        assert!(
            chat.contains("relative(0.4)") && chat.contains("relative(0.6)"),
            "两栏宽度须用 relative(0.4)/relative(0.6),禁止写死像素(决策 1)"
        );
        // ②render_chat 不再吃 drawer 参数(右区常驻,不再是可选抽屉)
        let drawer_param = concat!("drawer: ", "Option<AnyElement>");
        assert!(
            !chat.contains(drawer_param),
            "阶段3 render_chat / 布局函数不得再以可选 drawer 决定右区显隐"
        );
        // ③右栏头左段遍历六模式注册表 + mode_meta
        assert!(
            chat.contains("RightPanelMode::ALL"),
            "右栏头左段须遍历 RightPanelMode::ALL 生成模式项"
        );
        assert!(
            chat.contains("mode_meta("),
            "右栏头 / 主体须用 mode_meta(mode) 驱动注册表"
        );
        // ④按会话右区状态字段
        assert!(
            wb.contains("right_by_session"),
            "Workbench 须持有 right_by_session: RightStateBySession"
        );
        assert!(
            rp.contains("pub struct RightStateBySession"),
            "数据层须有 RightStateBySession(阶段3 数据层 e534a88)"
        );
        // ⑤右区常驻:主 Render 的 Page::Chat 分支不再按 chat_context_open 注入抽屉
        let drawer_injection = concat!("self.chat_context_open", "()");
        assert!(
            !wb.contains(drawer_injection),
            "主 Render 不得再用 chat_context_open() 决定右区/抽屉显隐(右区常驻)"
        );
    }

    // ============ 阶段 4 · 右区文件浏览模式 回归守卫 ============

    /// 守卫(阶段 4 / B15、B16、B17、B8):右区 Files 模式须是目录树 + 只读
    /// 查看器(不再占位),按需展开、忽略目录、已打开文件按项目隔离、改动标记、
    /// 两种空态、三级联动项目派生。只认阶段 4 独有的新符号,避免被既有代码
    /// 里的同名字面量命中而假绿。
    #[test]
    fn stage4_files_mode_renders_tree_and_readonly_preview() {
        let chat = include_str!("chat.rs");
        let wb = include_str!("../workbench.rs");
        // ①Files 主体渲染函数(阶段4 独有)
        assert!(
            chat.contains("fn render_right_files"),
            "阶段4 须有 render_right_files 文件浏览主体渲染函数"
        );
        assert!(
            chat.contains("list_dir_on_demand("),
            "目录树须调用 list_dir_on_demand 按需展开,不递归整仓"
        );
        // ②Workbench 文件浏览状态(阶段4 独有字段)
        assert!(
            wb.contains("right_files: right_panel::RightFilesState"),
            "Workbench 须持有 right_files: RightFilesState(树展开/缓存/打开文件)"
        );
        // ③只读预览函数(阶段4 独有)
        assert!(
            chat.contains("fn render_right_preview"),
            "查看器须有只读预览渲染函数 render_right_preview"
        );
        // ④三级联动项目派生(阶段4 在右区主体内调用)
        assert!(
            chat.contains("resolve_project_from_session("),
            "右区文件浏览须由当前会话派生项目(三级联动 决策 6)"
        );
        // ⑤两种空态(阶段4 独有标记)
        assert!(
            chat.contains("right-files-empty-no-session") && chat.contains("right-files-empty-no-project"),
            "须有无会话 / 无项目两种空态"
        );
        // ⑥改动标记(阶段4 独有:树节点叠 [Diff])
        assert!(
            chat.contains("right-file-diff-tag"),
            "树节点 / 已打开文件须叠改动标记(命中 detail.changes.files)"
        );
    }

    // ============ 阶段 5 · 资料库模式迁入 + 当前会话操作 回归守卫 ============

    /// 守卫(阶段 5 / B21–B25、决策 23):右区主体按当前模式分派到原整页
    /// 渲染函数;set_right_mode 承接 show_page 副作用(洞察/记忆重载);筛选
    /// 值存进按会话状态;顶栏 [⋯] 有「当前会话」操作分组;⌘K 默认页签由
    /// 当前模式映射。只认阶段 5 独有符号,避免假绿。
    #[test]
    fn stage5_library_modes_wired_into_right_panel() {
        let chat = include_str!("chat.rs");
        let wb = include_str!("../workbench.rs");
        // ①右区主体分派函数 + 各整页函数原样复用
        assert!(
            wb.contains("fn render_right_body"),
            "阶段5 须有 render_right_body 按 mode 分派右区主体"
        );
        assert!(
            wb.contains("self.render_memory(cx)") && wb.contains("self.render_skills(cx)"),
            "记忆 / 技能整页函数须迁入右区(原样复用)"
        );
        assert!(
            wb.contains("self.render_insights(cx)") && wb.contains("self.render_cleanup("),
            "洞察 / 清理整页函数须迁入右区"
        );
        // ②set_right_mode 承接副作用(进洞察 reload_insights / 进记忆 reload_memories)
        assert!(
            chat.contains("reload_insights(cx)") || wb.contains("reload_insights(cx)"),
            "切到洞察模式须触发 reload_insights"
        );
        assert!(
            chat.contains("reload_memories(cx)") || wb.contains("reload_memories(cx)"),
            "切到记忆模式须触发 reload_memories"
        );
        // ③顶栏 [⋯] 当前会话操作分组(决策 23)
        assert!(
            chat.contains("chat-current-session") || chat.contains("Current session"),
            "顶栏 [⋯] 须有「当前会话」操作分组(导出/绑定/复制/收藏/删除)"
        );
        // ④⌘K 默认页签按当前模式映射
        assert!(
            wb.contains("palette_mode_for_right") || wb.contains("right_mode_palette_tab"),
            "⌘K 搜索面板默认页签须由当前右区模式映射"
        );
        // ⑤筛选值按会话状态(决策 19):RightSessionState 已有 memory/skills_filter
        assert!(
            wb.contains("memory_filter") || chat.contains("memory_filter"),
            "记忆 / 技能筛选须存进按会话状态"
        );
    }

    // ============ 阶段 6 · 删除整页与侧栏、启动直进主界面 回归守卫 ============

    /// 守卫(阶段 6 / B3、B4、决策 15、16、18、20):全应用单壳——主 Render
    /// 只渲染顶栏 + 左聊天 + 右功能区,不再挂侧栏 / 底部图标条 / 会话列表
    /// 与详情整页;冷启动直进主界面(Page::initial 恒 Chat,不再读环境变量);
    /// 顶栏 [⋯] 去掉页面导航,保留当前会话操作分组。
    #[test]
    fn stage6_single_shell_no_sidebar_no_page_dispatch() {
        let wb = include_str!("../workbench.rs");
        let chat = include_str!("chat.rs");
        // ①主 Render 不再出现整页外壳的渲染调用
        assert!(
            !wb.contains("row.child(self.render_sidebar(window, cx))"),
            "阶段6 主 Render 不得再挂 224px 侧栏"
        );
        assert!(
            !wb.contains(".child(self.render_session_list(cx))"),
            "阶段6 主 Render 不得再挂会话列表整页"
        );
        assert!(
            !wb.contains(".child(self.render_detail(window, cx))"),
            "阶段6 主 Render 不得再挂会话详情整页"
        );
        // ②启动直进主界面:不再读启动环境变量,initial 恒 Chat
        let env_var = concat!("HINDSIGHT_START", "_PAGE");
        assert!(
            !wb.contains(env_var),
            "阶段6 冷启动直进主界面,不再读启动环境变量"
        );
        let start = wb.find("fn initial() -> Self").unwrap();
        let body: String = wb[start..].chars().take(160).collect();
        assert!(
            body.contains("Page::Chat") && !body.contains("Page::Sessions"),
            "Page::initial() 须直接返回 Chat(无 Sessions 分支)"
        );
        // ③顶栏 [⋯] 不再有页面导航
        let nav_page = concat!("nav(Page", "::");
        assert!(
            !chat.contains(nav_page),
            "阶段6 [⋯] 须去掉页面导航(改由右区模式切换)"
        );
        // ④主 Render 恒挂 render_chat(单壳),不再按 page 分派整页
        assert!(
            wb.contains("let right_body = self.render_right_body(window, cx)"),
            "主 Render 须预算右区主体并交给 render_chat(单壳)"
        );
    }

    // ============ 阶段 7 · 差异模式 回归守卫 ============

    /// 守卫(阶段 7 / B7、B9、B10、B12):右区 Diff 模式复用 changes_view 的
    /// `render_changes_panel` / `side_by_side_body`(并排/内联自适应);所有
    /// `[差异]` 入口统一切到 Diff 并定位;`[跳回消息]` 复用 jump_to_change。
    #[test]
    fn stage7_diff_mode_wires_changes_panel_and_entries() {
        let wb = include_str!("../workbench.rs");
        let chat = include_str!("chat.rs");
        let cv = include_str!("changes_view.rs");
        // ①L2:工作区 Files/Diff 两子态统一走 render_code_body 代码主体
        // (左项目文件树 + 右半按子态切预览/并排 diff);并排 diff 仍复用
        // render_changes_panel / side_by_side_body,不再是独立占位视图。
        assert!(
            chat.contains("fn render_code_body")
                && wb.contains("RightView::TreeAndPreview => self.render_code_body")
                && wb.contains("RightView::SideBySideDiff =>")
                && wb.contains("self.render_code_body(cx)"),
            "L2:Files/Diff 两个 RightView 须统一分派到 render_code_body 代码主体"
        );
        assert!(
            cv.contains("fn side_by_side_body"),
            "差异主体须复用 side_by_side_body(并排 diff)"
        );
        assert!(
            cv.contains("can_full") || cv.contains("MIN_SIDE_WIDTH"),
            "差异并排/内联须按宽度自适应(708 并排 / 564 内联 / 聚焦)"
        );
        // ②[差异]入口统一切 Diff(阶段 3/4 的 open_chat_file 与树改动标记)
        assert!(
            chat.contains("RightPanelMode::Diff") || wb.contains("set_right_mode(right_panel::RightPanelMode::Diff"),
            "[差异]/改动卡/文件链接入口须切到 Diff 模式"
        );
        // ③[跳回消息] 映射
        assert!(
            cv.contains("fn jump_to_change") || wb.contains("jump_to_change("),
            "[跳回消息] 须复用 jump_to_change(seq/msg_ix 映射)"
        );
    }

    // ============ 阶段 8 · 左栏头输入节点条 回归守卫 ============

    /// 守卫(阶段 8 / B18、决策 7、8):左栏头用 `extract_input_nodes` 生成
    /// 横向常驻节点条(每轮用户输入一个节点),>12 轮折叠进浮层;点节点滚到
    /// 该轮并高亮,消息流不折叠;浮层开合不改消息容器 id。
    #[test]
    fn stage8_left_header_renders_input_node_strip() {
        let chat = include_str!("chat.rs");
        // 只认阶段 8 独有的新符号;用 concat! 拆串避免 include_str! 自指假绿。
        let extract = concat!("extract_input_nodes", "(");
        assert!(
            chat.contains(extract),
            "左栏头须用 extract_input_nodes 生成输入节点条"
        );
        let render_fn = concat!("fn render_input", "_nav");
        assert!(
            chat.contains(render_fn),
            "须有底部输入导航胶囊渲染函数 render_input_nav(L4 取代顶部条)"
        );
        let popover = concat!("chat-input-node", "-popover");
        assert!(
            chat.contains(popover),
            ">12 轮折叠须有节点浮层(不占栏头、不改消息容器 id)"
        );
        let scroll = concat!("node_scroll_to", "_message");
        assert!(
            chat.contains(scroll),
            "点节点须按 message_index 滚到目标轮(不折叠消息流)"
        );
    }

    // ============ 阶段 9 · 键盘/窄窗口/收尾 回归守卫 ============

    /// 守卫(阶段 9 收尾):数据层 right_panel.rs 的过渡模块级
    /// `#![allow(dead_code)]` 已删(改为精准局部标注,注册表/待接线 API 保留);
    /// workbench 子树的整页遗留符号以「阶段 9 收尾登记」注释统一登记保留
    /// (物理删除另立清理任务);DESIGN.md 已同步 B 方案 v2 单壳与右区模式。
    #[test]
    fn stage9_cleanup_removes_transition_allows() {
        let rp = include_str!("right_panel.rs");
        let wb = include_str!("../workbench.rs");
        let allow_dead = concat!("#![allow(dead_", "code)]");
        assert!(
            !rp.contains(allow_dead),
            "right_panel.rs 须无模块级 allow(dead_code)(冗余 API 已物理删除)"
        );
        assert!(
            !wb.contains(allow_dead),
            "workbench 子树须无模块级 allow(dead_code)(物理清理完成)"
        );
        // DESIGN.md 同步(存在且含 B 方案 v2 单壳 / 右区模式描述)
        let design = include_str!("../../../../DESIGN.md");
        assert!(
            design.contains("B 方案 v2") || design.contains("右功能区"),
            "阶段9 须同步 DESIGN.md(页面结构/模式列表)"
        );
    }

    // ============ 阶段 10 · 版本库 diff(方案 A)回归守卫 ============

    /// 守卫(方案 A):「差异」面板接到 git/svn 真实工作区改动——左=版本库
    /// 基线源码,右=工作区当前文件。锁住四处接线,防止后续改动把并排数据源
    /// 又退回「从会话转录反推改动前整文件」(文件后来被改过就退化成片段内联)。
    #[test]
    fn stage10_vcs_diff_wires_baseline_into_side_by_side() {
        let lib = include_str!("../../../hindsight-core/src/lib.rs");
        let core_vcs = include_str!("../../../hindsight-core/src/vcs.rs");
        let cv = include_str!("changes_view.rs");
        let wb = include_str!("../workbench.rs");
        // ① core 注册 vcs 模块,且提供 snapshot / VcsSnapshot / diff_for
        assert!(
            lib.contains(concat!("pub mod ", "vcs;")),
            "core 须注册 vcs 模块"
        );
        assert!(
            core_vcs.contains(concat!("pub fn ", "snapshot("))
                && core_vcs.contains(concat!("pub struct ", "VcsSnapshot"))
                && core_vcs.contains(concat!("fn diff_for", "(")),
            "vcs 须提供 snapshot / VcsSnapshot / diff_for"
        );
        // ② 后台加载任务产出 vcs 快照并注入面板
        assert!(
            wb.contains(concat!("vcs::", "snapshot("))
                && wb.contains(concat!(".with_vcs", "(")),
            "workbench 后台任务须抓 vcs 快照并用 with_vcs 注入面板"
        );
        // ③ compute 优先用版本库基线整文件产出 full_view(左右并排)
        assert!(
            cv.contains(concat!("fn with_vcs", "(mut self"))
                && cv.contains(concat!("vcs.diff_for", "(&key"))
                && cv.contains(concat!("full_view(&d.old", ", &d.new")),
            "compute 须优先用 VcsDiff 的 old/new 走 full_view(左=源码,右=改动)"
        );
        // ④ 版本库可用时文件列表改用 status 全量改动
        assert!(
            cv.contains(concat!("self.files = Rc::new(vcs.files", ".clone())")),
            "接入 git/svn 后文件列表须切到 status 全量改动文件"
        );
    }

    // ============ 阶段 11 · 右列可编辑 回归守卫 ============

    /// 守卫(用户诉求「右边代码可编辑」):并排 diff 右列(改动后/工作区文件)
    /// 可就地编辑、原子写回磁盘、刷新内存 diff 缓存立即重算,并在切文件/
    /// 关面板时退出编辑态丢弃未保存内容,避免编辑器内容串到别的文件。
    #[test]
    fn stage11_right_pane_is_editable_and_saves_to_disk() {
        let cv = include_str!("changes_view.rs");
        // ① 引入可编辑代码编辑器(Editor / EditorState)
        assert!(
            cv.contains(concat!("gpui_component::input::{Editor, ", "EditorState}")),
            "须引入 Editor/EditorState 作为右列可编辑控件"
        );
        // ② 进入编辑 / 保存 / 取消三方法 + 编辑态主体与工具栏
        assert!(
            cv.contains(concat!("fn start_editing", "("))
                && cv.contains(concat!("fn save_editing", "("))
                && cv.contains(concat!("fn cancel_editing", "("))
                && cv.contains(concat!("fn editable_body", "("))
                && cv.contains(concat!("fn edit_toolbar", "(")),
            "须有 编辑/保存/取消 + 编辑态主体 + 工具栏"
        );
        let vcs = include_str!("../../../hindsight-core/src/vcs.rs");
        // ③ 保存走原子写(core 纯函数 临时文件+rename)+刷新缓存重算 diff
        assert!(
            vcs.contains(concat!("pub fn write_worktree_file", "("))
                && vcs.contains("hindsight-tmp")
                && vcs.contains(concat!("std::fs::rename", "(&tmp, path)")),
            "core 须提供原子写工作区文件纯函数"
        );
        assert!(
            cv.contains(concat!("vcs::write_worktree_file", "(&p, &text)"))
                && cv.contains(concat!("merged.clear", "()"))
                && cv.contains(concat!("vcs_mut.diffs", ".iter_mut()")),
            "保存须复用原子写并同步刷新 vcs 快照与 merged 缓存"
        );
        // ④ 两处 diff 渲染在编辑态分流到 editable_body
        assert!(
            cv.matches("editable_body(&view, cx)").count() >= 2,
            "render_code_diff 与 render_changes_panel 两处都须支持编辑态"
        );
        // ⑤ 切文件 / 关面板退出编辑态
        assert!(
            cv.contains(concat!("fn leave_editing", "("))
                && cv.contains("leave_editing(detail)"),
            "须有 leave_editing 并在切文件/关面板时调用,避免编辑器串文件"
        );
    }

    // ============ 阶段 12 · 拖窗口不触发文本拖选 回归守卫 ============

    /// 守卫(用户 2026-11-23「拖动整个窗口再移动到聊天对话里面会触发拖动选中」):
    /// 自绘标题栏的窗口拖拽区(HTCAPTION)按下时,须抑制 gpui-component 的
    /// 窗口级文本拖选,否则系统拖窗期间光标扫过正文会把选择一路拉蓝。抑制
    /// 只设标志,不得 stop_propagation / prevent_default——NC 鼠标事件被判
    /// handled 后不再交回 DefWindowProc,窗口就拖不动了。
    #[test]
    fn stage12_window_drag_area_suppresses_text_selection() {
        let chat = include_str!("chat.rs");
        let drag = "window_control_area(WindowControlArea::Drag)";
        assert!(chat.contains(drag), "顶栏空白须仍是窗口拖拽区(HTCAPTION)");
        // 拖拽区 on_mouse_down 里须调抑制(且紧邻 Drag,避免别处误命中)
        let suppress = concat!(
            "GlobalState::suppress_text_selection",
            "(cx)"
        );
        assert!(
            chat.contains(suppress),
            "拖窗按下须调 GlobalState::suppress_text_selection 阻止窗口级拖选"
        );
        // 抑制注释段里明确禁止 stop_propagation / prevent_default;取 Drag 之后
        // 到下一个 .child 之间的片段核对,确保没有真的调用这两个方法。
        let seg_start = chat.find(drag).unwrap();
        let seg_end = chat[seg_start..]
            .find("\n            )")
            .map(|i| seg_start + i)
            .unwrap_or(chat.len());
        let segment = &chat[seg_start..seg_end];
        assert!(
            !segment.contains("stop_propagation()")
                && !segment.contains("prevent_default()"),
            "拖窗区不得 stop_propagation/prevent_default,否则吞掉系统拖窗"
        );
    }

    // ============ 阶段 13 · 正文文件链接真正打开右侧预览 回归守卫 ============

    /// 守卫(用户 2026-11-23「点击这两个没有提示找不到,也没有跳转」):
    /// B 方案 v2 右区常驻后,预览由 right_files.active_file() 驱动,而旧的
    /// open_chat_file 只写 context_open / detail.context.selected(新右区不读),
    /// 导致正文里命中 File 的链接(绝对路径)既不弹提示也不跳转。修复须在
    /// 非 Diff(Files/Preview)分支把 path 按项目根转成相对路径后登记进
    /// right_files.open_file(set_active),且仅在 path 位于项目内时登记,
    /// 避免把项目外绝对路径硬塞进项目树。
    #[test]
    fn stage13_open_chat_file_registers_right_files_preview() {
        let chat = include_str!("chat.rs");
        let start = chat
            .find("fn open_chat_file(")
            .expect("须有 open_chat_file");
        let end = chat[start..]
            .find("\n    /// 顶部工具条里的项目入口")
            .map(|i| start + i)
            .unwrap_or(chat.len());
        let body = &chat[start..end];
        assert!(
            body.contains(concat!("right_files.", "open_file")),
            "open_chat_file 须把命中文件登记进 right_files.open_file(真正在右侧打开预览)"
        );
        assert!(
            body.contains("strip_prefix"),
            "绝对路径须按项目根 strip_prefix 成相对路径后再登记"
        );
        assert!(
            body.contains("resolve_project_from_session"),
            "须从当前会话派生项目根,而非用全局/写死路径"
        );
        // 仅非 Diff 分支接线:Diff 仍走 diff 面板,不改 right_files 预览
        assert!(
            body.contains("ContextTab::Diff") || body.contains("matches!(tab"),
            "须保留 ContextTab::Diff 的分支判断,只给 Files/Preview 接线"
        );
    }

    // ============ 阶段 14 · 聊天滚动位置 默认最新 / 按会话恢复 / 一键回到底 守卫 ============

    /// 守卫(用户 2026-11-23「每次打开软件都停在第一次对话、找最新很麻烦」,
    /// 选方案 C + 一键回到最新):ListState 进程内常驻(切会话不丢滚动态),
    /// 需持久化的是进程重启这一跳。要求:①按会话(u64 id)把滚动锚点与轮次
    /// 游标存进独立 prefs;②离开会话/切会话前读 logical_scroll_top() 捕获当前
    /// 位置;③启动读盘 scroll_to 恢复,无记录的会话默认最新(Bottom 末尾 +
    /// nav_cursor 落在 total-1);④底部胶囊有「一键回到最新」按钮强制滚到末尾。
    #[test]
    fn stage14_scroll_memo_jump_latest_and_default_latest() {
        let chat = include_str!("chat.rs");
        // 所有指纹用 concat! 拆开:守卫自身源码不得连续命中(否则自命中假绿)。
        let pref = concat!("SCROLL", "_PREF");
        let file = concat!("chat_scroll", ".json");
        let memo = concat!("scroll", "_memo");
        let top = concat!("logical_scroll", "_top()");
        let capture = concat!("capture_active", "_scroll");
        let restore = concat!("restore", "_scrolls");
        let latest = concat!("chat-input-nav", "-latest");
        let jump = concat!("jump_to", "_latest");
        assert!(
            chat.contains(pref) && chat.contains(file),
            "滚动位置须按会话持久化到独立 prefs 文件 chat_scroll.json"
        );
        assert!(
            chat.contains(memo),
            "须有按会话 id 记录的滚动位置表 scroll_memo"
        );
        assert!(
            chat.contains(top),
            "离开会话前须读 ListState::logical_scroll_top() 捕获当前位置"
        );
        assert!(
            chat.contains(capture),
            "切会话/离开启须调 capture_active_scroll() 写盘"
        );
        assert!(
            chat.contains(restore),
            "启动须按记录 restore_scrolls() 恢复各会话滚动位置"
        );
        assert!(
            chat.contains(latest),
            "底部胶囊须有『一键回到最新』按钮 chat-input-nav-latest"
        );
        assert!(
            chat.contains(jump),
            "一键回到底须有 jump_to_latest() 把列表滚到末尾并置游标到末尾"
        );
    }

    /// 阶段 14 纯单测:「默认最新」= total-1,空会话不越界;滚动快照可 serde 往返。
    #[test]
    fn stage14_nav_at_latest_and_scroll_memo_roundtrip() {
        use super::{nav_at_latest, SavedScroll, ScrollMemo};
        assert_eq!(nav_at_latest(0), 0, "空会话回落到 0,不越界");
        assert_eq!(nav_at_latest(1), 0);
        assert_eq!(nav_at_latest(76), 75, "76 轮默认落在第 76 轮(下标 75)");
        let saved = SavedScroll {
            item_ix: 1387, // == 消息数,表示「在末尾」
            offset_in_item: 0.0,
            nav_cursor: 75,
        };
        let mut memo: ScrollMemo = ScrollMemo::new();
        memo.insert(17, saved);
        let json = serde_json::to_string(&memo).unwrap();
        let back: ScrollMemo = serde_json::from_str(&json).unwrap();
        let s = back.get(&17).expect("按会话 id 取回");
        assert_eq!(s.item_ix, 1387);
        assert_eq!(s.nav_cursor, 75);
        assert!(back.get(&18).is_none(), "不同会话互不串位置");
    }

    // ============ 阶段 15 · 正文链接「项目外文件」不静默 回归守卫 ============

    /// 守卫(用户 2026-11-23「点击这两个没有提示找不到,也没有跳转」余项):
    /// chat_file_path 对本机存在但**不在项目根内**的绝对路径也返回 Some,而
    /// open_chat_file 的 strip_prefix 失败时会静默跳过(既不预览也不回退),
    /// 导致点这类链接毫无反应。契约:open_chat_file 返回是否成功登记了应用内
    /// 预览;handle_chat_link_click 在「命中文件」分支据该结果回退到
    /// open_session_href(系统文件管理器 / 外链 / 远程提示),恢复原有能力。
    #[test]
    fn stage15_chat_link_project_external_falls_back_instead_of_silence() {
        let chat = include_str!("chat.rs");
        // open_chat_file 须返回 bool(是否登记成功)供调用方决定回退
        let ocf = chat.find("fn open_chat_file(").expect("须有 open_chat_file");
        let sig_end = chat[ocf..].find("{").map(|i| ocf + i).unwrap_or(chat.len());
        let sig = &chat[ocf..sig_end];
        assert!(
            sig.contains(concat!("-> ", "bool")) || chat[ocf..ocf + 400].contains(concat!("-> ", "bool")),
            "open_chat_file 须返回 bool(是否成功登记预览)"
        );
        // handle_chat_link_click:open_chat_file 调用点之后仍须有回退
        let hstart = chat.find("fn handle_chat_link_click(").expect("须有 handle_chat_link_click");
        let hend = chat[hstart..]
            .find("/// 助手 Markdown 正文的链接回调")
            .map(|i| hstart + i)
            .unwrap_or(chat.len());
        let body = &chat[hstart..hend];
        let ocf_call = body.find(concat!("open_chat_", "file(")).unwrap();
        assert!(
            body[ocf_call..].contains(concat!("open_session_", "href")),
            "命中文件但项目外(open_chat_file 返回 false)时须回退 open_session_href,不能静默"
        );
    }

    // ============ 收尾① 死代码物理清理 回归守卫 ============

    /// 守卫(收尾①):阶段 6 删整页后的过渡模块级 `allow(dead_code)` 全部删除;
    /// 孤立死代码物理删除(render_session_list 整页、switch_session/
    /// close_session、CloseResult import、right_panel 冗余 API);
    /// 与活代码/B25 接线交织的侧栏组件体系改用精准局部标注(带原因说明)。
    /// ui.rs / workbench.rs / right_panel.rs 无模块级 allow,right_panel.rs
    /// 零局部 allow(注册表 API 已物理清理),编译零 warning。
    #[test]
    fn cleanup_physically_removes_dead_code_allows() {
        let wb = include_str!("../workbench.rs");
        let ui = include_str!("../ui.rs");
        let chat = include_str!("chat.rs");
        let rp = include_str!("right_panel.rs");
        let module_allow = concat!("#![allow(dead_", "code)]");
        let local_allow = concat!("#[allow(dead_", "code)]");
        for (name, src) in [("workbench.rs", wb), ("ui.rs", ui), ("right_panel.rs", rp)] {
            assert!(
                !src.contains(module_allow),
                "{name} 须删除模块级 allow(dead_code)(死代码物理清理)"
            );
        }
        assert!(
            !rp.contains(local_allow),
            "right_panel.rs 须删除所有局部 allow(dead_code)(冗余 API 已物理删除)"
        );
        // 孤立死代码须物理删除(用 concat 拆串避免自指)
        let session_list = concat!("fn render_session", "_list");
        assert!(!wb.contains(session_list), "整页 session_list 须物理删除");
        let switch = concat!("fn switch", "_session");
        let close = concat!("fn close", "_session");
        assert!(!chat.contains(switch), "switch_session 须物理删除");
        assert!(!chat.contains(close), "close_session 须物理删除");
    }

    // ============ 收尾② 资料库 940/1180 比例重排 回归守卫 ============

    /// 守卫(收尾② / B6、B12、B21、B22、决策 17):资料库模式(记忆/技能)的
    /// 列表 + 阅读面按窗口宽度派生——1180 宽右区 708 → 列表 240 / 阅读面 468,
    /// 940 宽右区 564 → 列表 200 / 阅读面 364;右区主体用 `mode_meta(mode).view`
    /// 注册表驱动分派;洞察看板按宽度换行。用 concat! 拆串避免自指。
    #[test]
    fn library_modes_use_responsive_list_reader_widths() {
        let wb = include_str!("../workbench.rs");
        let mem = include_str!("memory.rs");
        let sk = include_str!("skills.rs");
        // ①列表宽按 viewport 派生(不再用整页 columns().1)
        let list_width = concat!("right_list_width", "(");
        assert!(
            wb.contains(list_width),
            "须有 right_list_width(viewport_width) 按窗口宽派生右区列表宽"
        );
        assert!(
            mem.contains("right_list_width") && sk.contains("right_list_width"),
            "记忆 / 技能列表宽须改用右区派生宽(不再用整页 columns().1)"
        );
        // ②两档宽度阈值(1180 → 240 / 940 → 200)在纯函数里
        let rp = include_str!("right_panel.rs");
        assert!(
            rp.contains("240.0") && rp.contains("200.0"),
            "列表宽须有 240 / 200 两档(1180 / 940)"
        );
        // ③用注册表 view 驱动右区主体分派
        let meta_view = concat!("mode_meta(mode).", "view");
        assert!(
            wb.contains(meta_view) || wb.contains("meta.view"),
            "右区主体须用 mode_meta(mode).view 注册表驱动分派"
        );
        // ④可复现逐模式验证入口
        let env_mode = concat!("HINDSIGHT_RIGHT", "_MODE");
        assert!(
            wb.contains(env_mode),
            "须有 HINDSIGHT_RIGHT_MODE 验证入口(940/1180 逐模式真机复核)"
        );
    }

    /// 守卫(用户 2026-11-20 报「顶栏中间空白拖不动」):自绘标题栏的中间
    /// 空白拖拽区 `flex_1().window_control_area(Drag)` 必须带显式高度。
    /// 父容器 `items_center()` 按内容定高,空 div 的 flex_1 只给宽度,
    /// 不给 .h_full()/ .h(...) 会塌成 0 高 → Windows 命中测试找不到 HTCAPTION
    /// 热区、整片空白拖不动(右侧按钮有 h 故仍能点,恰好印证高度缺失)。
    #[test]
    fn chat_toolbar_drag_spacer_has_explicit_height() {
        let chat = include_str!("chat.rs");
        let marker = concat!("window_control_area(WindowControlArea::", "Drag)");
        let at = chat
            .find(&marker)
            .expect("顶栏中间空白须挂 window_control_area(Drag)");
        // 取该调用前一段链式文本(源码会把链式方法折成多行)
        let seg = &chat[at.saturating_sub(200)..at + marker.len()];
        assert!(
            seg.contains("flex_1"),
            "拖拽 spacer 须用 flex_1 撑满顶栏中段空白宽度"
        );
        assert!(
            seg.contains(".h(zpx(28.))") || seg.contains(".h_full()"),
            "Drag spacer 须带显式高度(h_full 或 h(zpx(28.))),否则 items_center 下空 div 塌成 0 高、整片空白拖不动窗"
        );
    }

    /// 守卫(用户 2026-11-20「这部不要显示你助手这些没必要的信息」):
    /// 聊天消息气泡顶部不再渲染「你」/「助手」角色署名。消息靠左右对齐
    /// (justify_end / justify_start)+气泡底色区分发送方,署名属冗余信息。
    /// 注意只约束 chat_bubble 内的角色标签,不误伤工具卡「Tool output」、
    /// 「Thinking…」、错误提示等其它小字标签。
    #[test]
    fn chat_bubble_has_no_role_label() {
        let chat = include_str!("chat.rs");
        let you = concat!("t(\"", "You\")");
        let assistant = concat!("t(\"", "Assistant\")");
        assert!(
            !chat.contains(you),
            "消息气泡不得再显示角色署名「你」(You)"
        );
        assert!(
            !chat.contains(assistant),
            "消息气泡不得再显示角色署名「助手」(Assistant)"
        );
        // 左右对齐判据仍在,去掉署名后仍靠对齐区分发送方
        assert!(
            chat.contains("justify_end") && chat.contains("justify_start"),
            "去掉署名后仍须保留 is_user 左右对齐来区分发送方"
        );
    }

    /// 阶段 1(消息流虚拟化):每会话的虚拟化 ListState 与会话同序,
    /// 且用 ListAlignment::Bottom(聊天日志底部对齐 + follow-tail)。守卫锁死
    /// 字段与三处同步点(构造 / add_session / 派生),漏一处就会错位复用滚动态。
    #[test]
    fn chat_virtual_list_state_kept_in_sync_with_sessions() {
        let chat = include_str!("chat.rs");
        assert!(
            chat.contains("lists: Vec<gpui::ListState>"),
            "ChatState 须有与会话同序的 lists 字段(每会话一个虚拟化列表)"
        );
        assert!(
            chat.contains("gpui::ListAlignment::Bottom"),
            "聊天消息列表须 Bottom 对齐(聊天日志 + 流式 follow-tail)"
        );
        // 三处 push/初始化都要同时维护 lists,统计出现次数
        let list_new = chat.matches("gpui::ListState::new(").count();
        assert!(
            list_new >= 1,
            "构造时须为每个会话建 ListState"
        );
        let list_push = chat.matches("self.lists.push(").count();
        assert!(
            list_push >= 2,
            "add_session 与派生会话两处新增会话都要 push ListState"
        );
        // active_list 访问器
        assert!(
            chat.contains("fn active_list("),
            "须提供 active_list() 取当前会话的 ListState"
        );
    }

    /// 阶段 2(消息流虚拟化):长会话不再每帧全量重建所有气泡。守卫锁死
    /// render_chat_messages 改用 gpui::list(只测/绘可见行)+ 每帧按消息数
    /// 对账 splice + 节点定位改走 ListState::scroll_to(ListOffset)。
    /// 这几条是「滚动体系从 ScrollHandle 切到 ListState」自洽的必要条件,
    /// 漏一条就会退回全量渲染或滚动错位(历史反复踩的布局坑)。
    #[test]
    fn chat_messages_use_virtualized_list_with_count_reconcile() {
        let chat = include_str!("chat.rs");
        assert!(
            chat.contains("gpui::list("),
            "消息流须用 gpui::list 虚拟化(只渲染可见气泡)"
        );
        assert!(
            chat.contains(".item_count()") && chat.contains(".splice("),
            "渲染须按 item_count 对账消息数并 splice 对齐(流式/clear 不漏同步)"
        );
        let full_scan = concat!(
            "for (i, m) in session.messages.iter().",
            "enumerate()"
        );
        assert!(
            !chat.contains(full_scan),
            "不得再全量 for 循环构建所有气泡(虚拟化的对立面)"
        );
        assert!(
            chat.contains("ListOffset {") && chat.contains(".scroll_to("),
            "节点定位须按消息下标 scroll_to(ListOffset),不再估算像素 set_offset"
        );
        // 滚动条挂在 ListState 上(list 自带体系),不再用 ScrollHandle 那套
        let old_scrollbar = concat!("col.vertical_scrollbar", "(scroll)");
        assert!(
            !chat.contains(old_scrollbar),
            "消息容器不得再挂 ScrollHandle 滚动条(已切 ListState 体系)"
        );
    }

    /// 性能批次 P1:右区文件预览不得每帧同步读盘。render_right_preview 每次
    /// notify(鼠标移动/流式/hover/切标签)都会重建,裸 std::fs::read + UTF8 +
    /// fenced 包装必须换成按 (path,mtime,len) 命中的文本缓存。
    #[test]
    fn right_preview_text_is_cached_not_read_every_frame() {
        let chat = include_str!("chat.rs");
        let rp = include_str!("right_panel.rs");
        assert!(
            chat.contains("preview_text("),
            "render_right_preview 须走 RightFilesState 的缓存文本访问器"
        );
        assert!(
            rp.contains("preview_cache"),
            "RightFilesState 须有预览文本缓存字段"
        );
        // 裸 fs::read 不应再出现在 chat.rs 的预览路径里
        let naked = concat!("let bytes = std::fs::read", "(&abs)");
        assert!(
            !chat.contains(naked),
            "预览路径不得再每帧裸 std::fs::read"
        );
    }

    /// 布局批次 L1:右区工作区组(Files/Diff)在栏头合并为单个「Code」项,
    /// 底层 Files/Diff 仍作内部子状态复用(不动持久化/42 处 detail 链路)。
    #[test]
    fn right_header_merges_workspace_modes_into_single_code_tab() {
        let chat = include_str!("chat.rs");
        assert!(
            chat.contains("fn render_chat_right_panel("),
            "右区栏头渲染函数须存在"
        );
        // 合并后的工作区组单一入口
        let merged = concat!("workspace_code", "_tab");
        assert!(
            chat.contains(merged),
            "工作区组须合成为单个 Code 栏头项(合并入口 helper)"
        );
        assert!(
            chat.contains("fn render_chat_right_panel(") && chat.contains("Code"),
            "Code 模式须有可见文案"
        );
    }

    /// 布局批次 L2:统一代码主体 render_code_body——左半恒为项目文件树,
    /// 右半按子态切(Files=单文件预览 / Diff=改动并排 diff 面板)。
    #[test]
    fn l2_code_body_unifies_tree_and_switches_right_half_by_submode() {
        let wb = include_str!("../workbench.rs");
        let chat = include_str!("chat.rs");
        assert!(
            chat.contains("fn render_code_body"),
            "chat.rs 须定义统一代码主体 render_code_body(与文件浏览方法同处)"
        );
        let dispatch = concat!("self.render_code_body", "(cx)");
        let dispatch_count = wb.matches(dispatch).count();
        assert!(
            dispatch_count >= 2,
            "workbench.rs 的 Files/Diff 两个 RightView 须都分派到 render_code_body,实得 {dispatch_count}"
        );
        let left_tree = concat!("render_right_tree", "(");
        assert!(
            chat.contains(left_tree),
            "render_code_body 左半须复用项目文件树 render_right_tree"
        );
        let preview = concat!("render_right_preview", "(");
        assert!(
            chat.contains(preview),
            "Files 子态右半须复用单文件预览 render_right_preview"
        );
        let panel = concat!("render_changes_panel", "(");
        assert!(
            chat.contains(panel) || wb.contains(panel),
            "Diff 子态右半须复用改动面板 render_changes_panel(并排 diff)"
        );
    }

    /// 布局批次 L3a:Diff 子态冷启动/open_detail 异步加载后 sel_key 为空,
    /// 会让 render_changes_panel 落到空源码视图(「这里还没有内容」)。渲染前
    /// 必须补默认选中第一个改动文件并生成 MergedView,并排 diff 才有数据。
    #[test]
    fn l3a_diff_submode_ensures_default_selection_before_render() {
        let wb = include_str!("../workbench.rs");
        let cv = include_str!("changes_view.rs");
        let ensure = concat!("ensure_diff_selection", "(");
        assert!(
            wb.contains(ensure),
            "Diff 子态渲染前须调 ensure_diff_selection 补默认选中"
        );
        let sync = concat!("sync_selected", "(");
        let merged = concat!("ensure_merged", "(");
        assert!(
            cv.contains(sync) && cv.contains(merged),
            "补选中须复用 sync_selected + ensure_merged"
        );
    }

    /// 布局批次 L3b:图 1 形态——代码模式右半改为精简并排 diff(不含改动
    /// 面板自带的左列表/筛选条),并在右半底部叠一条浮动胶囊工具条:
    /// 上/下切改动、< 文件 N/M > 切文件、并排/内联切换、保存/撤销只读禁用态。
    #[test]
    fn l3b_code_diff_view_and_floating_toolbar() {
        let chat = include_str!("chat.rs");
        let cv = include_str!("changes_view.rs");
        let diff_view = concat!("render_code_diff", "(");
        assert!(
            cv.contains("fn render_code_diff"),
            "changes_view.rs 须定义精简并排视图 render_code_diff"
        );
        assert!(
            chat.contains(diff_view),
            "render_code_body 的 Diff 子态右半须调 render_code_diff(而非整块改动面板)"
        );
        let toolbar = concat!("render_code_toolbar", "(");
        assert!(
            chat.contains("fn render_code_toolbar") && chat.contains(toolbar),
            "代码模式须有底部浮动胶囊 render_code_toolbar"
        );
        // 浮动胶囊的几组导航:切改动、切文件、并排/内联
        assert!(
            chat.contains("code-nav-prev") && chat.contains("code-nav-next"),
            "浮动胶囊须有上/下一处改动导航"
        );
        assert!(
            chat.contains("code-file-prev") && chat.contains("code-file-next"),
            "浮动胶囊须有 < 文件 N/M > 切换"
        );
    }

    /// 布局批次 L4:移除顶部 28px 输入节点条,改为消息区底部浮动胶囊
    /// 「第 N/M 轮 + 上/下切换」,复用 extract_input_nodes 与
    /// node_scroll_to_message(按消息下标定位,消息流不折叠)。
    #[test]
    fn l4_input_nav_is_bottom_capsule_not_top_strip() {
        let chat = include_str!("chat.rs");
        let nav = concat!("render_input_nav", "(");
        assert!(
            chat.contains("fn render_input_nav") && chat.contains(nav),
            "须有底部输入导航胶囊 render_input_nav"
        );
        let param = concat!("input_nav", ": AnyElement");
        assert!(
            chat.contains(param),
            "chat_column_with_right_panel 须增加 input_nav 覆盖层参数"
        );
        // 顶部条不再作为 left_header 传入(改传空占位),胶囊改走 input_nav
        let left_hdr_call = concat!("self.render_chat_left_header", "(cx)");
        assert!(
            !chat.contains(left_hdr_call),
            "render_chat 不得再把顶部输入节点条挂到 left_header"
        );
        let extract = concat!("extract_input_nodes", "(");
        assert!(
            chat.contains(extract) && chat.contains("node_scroll_to_message"),
            "底部胶囊须复用 extract_input_nodes + node_scroll_to_message"
        );
    }
}
