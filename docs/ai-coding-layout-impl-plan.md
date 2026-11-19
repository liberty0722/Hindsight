# B 方案实施方案（聊天页 Page::Chat 重构）

唯一依据：[ai-coding-layout-design.md](D:/MyProject/Hindsight/docs/ai-coding-layout-design.md)（12 条决策已定稿）。本方案只负责拆解落地，不新增设计；如果与设计文档冲突，以设计文档为准。

## 0. 总原则

- 实施顺序沿用设计文档：先稳底盘，再换单横条顶栏和左右分栏，最后接右区（模式栏头、目录树、查看器）和左侧输入节点条。
- 每个阶段单独提交。阶段结束时应用必须可用，`cargo check --workspace --all-targets`、clippy、`cargo test --workspace` 和改动文件的 `rustfmt --check` 都要通过。
- 每个阶段先写回归守卫，确认守卫变红，再改代码让它转绿。布局类改动必须有 `#[gpui::test]` 无头 bounds 回归，并附自截图或人工视觉复核记录。
- 元素 id 必须带实体维度（session_id、项目、路径哈希），不能随临时状态（收起、浮层开合、模式）变化。
- 详情页 `render_detail` 和三栏 `render_context_drawer` 一字不动（决策 11）。
- 一期不做 accept/reject、IDE 写操作和编辑器跳行（决策 12）。

## 1. 现状与偏差

- 已提交 d987943：设计定稿，加上 [right_panel.rs](D:/MyProject/Hindsight/crates/hindsight/src/workbench/right_panel.rs) 数据/状态层（模式枚举、忽略目录、按需列目录、输入节点提取、项目派生、按项目隔离已打开文件，8 个测试）。这些可以直接复用。
- 未提交的 2b 改动（workbench.rs 新增 `b_chat_right_panel`，新建 b_layout.rs）偏离了设计文档：
  - 右区仍受 `chat_context_open` 控制，默认不常驻，违反 B5。
  - 主体复用 `context_body`，数据源是会话引用，而设计文档写的是目录树（B15）。
  - 侧栏未去，违反 B4。
  - 守卫 `page_chat_keeps_context_drawer_contract` 锁死的方向与设计文档相反。
- 可以保留的思路：`relative(0.6)` 相对父容器取宽、拷贝 Hsla 颜色以避开 E0502、gpui 无头量 bounds 的测试写法。

## 2. 阶段 0：前置决定与清理

1. 丢弃 2b 改动（已完成，2026-11-20）：已执行 `git checkout crates/hindsight/src/workbench.rs` 并删除 `b_layout.rs`，工作区回到 d987943。前面列出的可用思路在后续阶段重写。
2. 纠正记忆卡 mem_56c51f_25b71c5（已完成，2026-11-20）：改为「右区默认常驻、按会话可收起；数据源是项目目录树；chevron 和 open_chat_file 迁移为展开右区并定位文件；宽度相对父容器取 60%；改布局前先写守卫」。
3. 聊天页去掉侧栏后，页面导航放在哪里（已定方案 A，2026-11-20）：
   - 页面切换入口（会话/记忆/技能/洞察/清理会话/设置）收进顶栏 `[⋯]` 菜单。
   - 刷新/同步状态改成顶栏里的小转圈，只在进行中显示。
   - 从 `[⋯]` 进入其他页面走现有 `show_page`。那些页面照旧显示 224px 侧栏和底部图标条，主体不改；底部 🗨 图标负责回到聊天页。
   - 回到聊天页时，当前会话和右区状态保持不变。阶段 2 要补一条回归：聊天页 → 记忆页 → 聊天页，active 会话和 agent 不变。
4. 面包屑分组树用懒加载（已定，2026-11-20）：平时只用侧栏现有的 12 条；打开下拉时，才查询该 agent 下的全部会话，按项目分组，组内按时间倒序；加载中显示占位。

## 3. 阶段 1：稳底盘与基线守卫（B13）

- 目标：在不改外观的前提下，给现有聊天三段容器补齐回归，作为后续重排的安全网。
- 涉及位置：[chat.rs](D:/MyProject/Hindsight/crates/hindsight/src/workbench/chat.rs) 的 `chat_column_with_drawer`、`chat_message_layer`、`render_chat_messages`、`chat_layout_key`。
- 测试：
  - 逐会话：顶栏、消息区、输入区的 bounds 互不重叠，消息区高度 > 0。
  - 消息滚动容器 id 含 session_id，切换会话和收起状态时 id 保持稳定。
  - 940×620、150% 缩放、浅色和深色下不塌缩。
- 退出标准：基线测试全绿，提交「test: 聊天页底盘布局基线守卫」。

## 4. 阶段 2：单横条顶栏，Chat 页去侧栏（B1、B2、B2b、B3、B4）

- 新增 `render_chat_top_bar`，替代 `render_chat_header` 和 `render_chat_tabs`。一条横栏从左到右依次是：
  - agent 下拉：复用 `selected_agent` 和 `sync_sidebar` 的联动。
  - 面包屑「项目 › 会话」：项目段是派生显示（决策 6），由所选会话的 `project_path` 经 `resolve_project_from_session` 得出。点击弹出分组树 popover，按项目分组，折叠态复用 `session_groups_collapsed`，点会话走 `open_sidebar_session_in_chat`。三级联动关系是：agent → 项目 → 会话。
  - 右侧：模型、`+` 新会话、⌘K、`[⋯]`（含页面导航，见阶段 0 第 3 条）。
- 主 Render 改为 `.when(!self.changes_focus() && self.page != Page::Chat, sidebar)`。其他页面和详情页不变。
- 逐会话页签退场。切换会话只走面包屑分组树和 ⌘K。
- 测试：
  - Chat 页没有侧栏元素，主区宽度等于视口宽度。
  - 顶栏高度固定，不随内容换行。
  - 切换 agent 后，面包屑和分组树同步刷新。
  - 其他页面仍有侧栏。
- 视觉：顶栏单行，在 940 宽下不溢出（溢出部分省略号截断）。
- 退出标准：提交「feat(chat): 单横条顶栏 + 聊天页去侧栏」。

## 5. 阶段 3：左右分栏和等高栏头（B5、B6、B13、B14）

- 新布局函数（替代 `chat_column_with_drawer`）：
  - 外层 v_flex：顶栏（shrink_0），下面是 h_flex（flex_1、min_h_0）。
  - 左栏 `w(relative(0.4))`：28px 栏头 + `chat_message_layer` + 输入区。
  - 右栏 `w(relative(0.6))`：28px 栏头 + 主体，`border_l_1`。
  - 两栏都加 `min_w_0`，父层必须是 flex，以免子元素的 flex_1 失效。
  - 比例固定 60:40，不能拖动（决策 1）。
- 两个栏头等高，底边 hairline 贯通。左栏头先放占位，阶段 6 再接节点条。
- 右区默认常驻。新增按会话的收起状态 `right_collapsed: HashMap<source_key, bool>`，替代 `chat_context_open` 判定：
  - chevron 改为切换收起状态。
  - `open_chat_file` 改为展开右区，切到对应模式并选中文件。
  - 旧测试同步迁移。
- `[聚焦 ⤢]`（决策 10）：隐藏左聊天，右区占满。
- 测试：
  - 两栏 bounds 不重叠、不塌缩，右/左宽度 ≈ 1.5。
  - 两个栏头的 y 和高度相同。
  - 收起后左栏占满；展开后恢复。
  - 聚焦后右栏占满。
  - chevron 和文件链接都能打开右区。
  - 滚动容器 id 不随收起状态变化。
- 退出标准：提交「feat(chat): 左右 40:60 分栏 + 等高栏头 + 右区常驻」。

## 6. 阶段 4：右区文件浏览模式（B19、B15、B16、B17、B11、B8）

- 状态 `RightPanelState`（新增到 Workbench）：
  - 按会话记忆当前模式（`RightPanelMode`）。
  - 按项目记录 expanded_dirs 和 dir_cache。目录只在展开时调用 `list_dir_on_demand` 读一次，不能每帧读文件系统。
  - `OpenFilesByProject`：已打开文件按项目隔离保留（决策 5）。
  - active_file 和目录树收起状态。
- 右栏头左段是模式切换器（决策 2）：`[文件浏览][差异][＋]`，`[＋]` 只是占位（决策 3）；右段放当前模式的操作，由 `mode_meta` 提供。
- 主体是「目录树 + 查看器」：
  - 目录树按需展开，忽略 `IGNORED_DIRS`（决策 4）。行 id 用路径哈希。
  - 查看器默认只读预览，不设小切换（挂法 1）。从 `context_preview` 抽出 `preview_file(path, project)` 共用，详情页行为保持不变。
  - 已打开文件显示为一排小页签，切换项目时换成该项目自己的一组。
- 改动标记：在树节点和已打开文件上叠加 `[差异]` 标记，按 `detail.changes.files` 的 `path_key` 匹配。点击切到差异模式并定位到该文件。
- 回退：取不到 project_path 时，显示「Unknown project」和 `[Bind project]`，复用 `project_usable` 的判定。
- 聊天正文的文件链接（B8）经 `open_chat_file` 在右区打开。
- 测试：
  - 忽略目录不出现。
  - 展开只读一次目录（计数）。
  - 切换项目后已打开文件隔离。
  - 带改动的节点有标记。
  - 无项目时出现回退。
  - 行 id 稳定。
  - 树和查看器的 bounds 不重叠。
- 退出标准：提交「feat(chat): 右区文件浏览模式（目录树 + 只读查看器）」。

## 7. 阶段 5：差异模式（B7、B9、B10、B12）

- 复用 [changes_view.rs](D:/MyProject/Hindsight/crates/hindsight/src/workbench/changes_view.rs) 的 `side_by_side_body` 以及 `panel.merged` / `MergedView::Full`。需要时按需调用 `open_detail` 准备 `detail.changes`。
- 宽度：去掉侧栏后右区约为 1180×0.6 ≈ 708，每侧约 354，满足 `MIN_SIDE_WIDTH`（300）时并排显示。不满足时退回内联，或提示使用 `[聚焦 ⤢]`。
- 所有 `[差异]` 入口（树标记、聊天改动卡、文件链接）都切到差异模式（挂法 1）。
- `[跳回消息]`（B12）：把 change 的 seq/msg_ix 映射到聊天消息索引。风险：聊天消息由 transcript 压平得到，不一定 1:1 对应，需要先写映射测试验证，失败时退化为跳到最近的一轮。
- 测试：
  - 宽 708 时两侧都 ≥ 300，并排显示。
  - 940 宽时退回内联。
  - 聚焦后切回并排。
  - 各入口都切到差异模式。
  - 映射用例。
- 退出标准：提交「feat(chat): 右区差异模式（并排/内联自适应）」。

## 8. 阶段 6：左栏头输入节点条（B18）

- 用 `extract_input_nodes(messages, 12)` 生成节点条，横向常驻在左栏头；超过 12 轮时折叠，点开浮层查看全部（决策 7，A+A1）。
- 点击节点：滚动到对应一轮并短暂高亮。消息流本身不折叠（决策 8）。
- 风险：消息容器是普通 overflow div 加 `ScrollHandle`，需要先确认能否用 `scroll_to_item`；不行就用子元素 bounds 计算偏移。
- 浮层开合不能导致消息容器 id 变化。
- 测试：
  - 节点数等于用户输入轮数，超过 12 轮时出现折叠入口。
  - 点击后滚动偏移指向目标轮。
  - 浮层开合前后 id 不变。
  - 栏头高度仍为 28。
- 退出标准：提交「feat(chat): 左栏头输入节点条 + 浮层」。

## 9. 阶段 7：键盘、窄窗口与收尾

- Esc 收起顺序：节点浮层 → 差异模式 → 聚焦 → 右区。
- 底部左右不对称（决策 9）：输入区只在左栏，右栏主体占到底。
- 窄窗口：最小 940×620 下全流程可用，不出现叠字、滚动失效或 header 消失。
- 清理：
  - 去掉 right_panel.rs 的 `#![allow(dead_code)]`。
  - 删除不再使用的 `render_chat_tabs` 和旧的 drawer 分支（详情页 `render_context_drawer` 保留）。
  - 同步 DESIGN.md。
- 验证：跑完设计文档「验证要求」里的全部自动化检查和无头回归，再走人工视觉清单（浅色/深色、150% 缩放、940×620、多会话切换、多项目切换）。
- 退出标准：提交「chore(chat): B 方案收尾与验证」。

## 10. 风险与回滚

- 底盘翻车（叠字、滚动、header 消失）：阶段 1 的守卫兜底。每个阶段单独提交，出问题时 `git revert` 该阶段即可。
- 目录读取性能：只按需读，加缓存，单目录条目设上限，忽略大目录。
- 差异数据依赖 `open_detail`：在后台准备，加载中显示占位，不阻塞聊天。
- 跳回消息映射不准：先测后接，退化为跳到最近一轮。
- GUI 视觉无法在 CI 中自动验收：每个阶段结束都要做人工复核，并在提交说明里记录。
