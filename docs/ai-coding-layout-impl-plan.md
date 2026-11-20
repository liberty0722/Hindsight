# B 方案实施方案 v2（单壳 + 功能页并入右区）

唯一依据：[ai-coding-layout-design.md](D:/MyProject/Hindsight/docs/ai-coding-layout-design.md) v2（决策 1–10、12、14 沿用 v1；15–23 全部用户已定）。本方案只负责拆解落地，不新增设计；与设计文档冲突时以设计文档为准。

## 0. 总原则

- 目标形态：全应用只有一个主界面（顶栏 + 左聊天 + 右功能区），启动即进入，右区默认文件浏览；右区六个模式「文件 差异 │ 记忆 技能 洞察 清理」；不设会话模式，切会话只走顶栏面包屑和 ⌘K；没有侧栏、底部图标条和整页切换。
- 顺序：先把壳搭起来（左右分栏、右区常驻、模式注册表、按会话状态），再接文件浏览（启动默认模式必须先可用），再逐个迁入资料库模式并把详情页头部操作挪进顶栏 `[⋯]`，最后删除 `Page` / 侧栏 / 图标条 / 会话列表与详情整页，并切换启动入口。差异、节点条放在后面。
- 每个阶段单独提交；阶段结束时应用必须可用，`cargo check --workspace --all-targets`、clippy、`cargo test --workspace`、改动文件 `rustfmt --check` 全部通过（历史格式差异不碰）。
- 每个阶段先写回归守卫，确认变红，再改代码转绿。布局改动必须有 `#[gpui::test]` 无头 bounds 回归（两帧 draw），并在提交说明里记录人工视觉复核结果。
- 元素 id 带实体维度（session_id、项目、路径哈希、模式名），不随收起、聚焦、浮层、模式切换等临时状态变化；`chat_layout_key` 只含 dark / zoom / width。
- 迁入右区的各模式主体函数尽量原样复用，只换挂载点、去掉对侧栏的依赖；原详情页的功能按决策 23 拆到左聊天 / 差异 / 文件 / 顶栏 `[⋯]`，行为与原来一致。
- 一期不做 accept/reject、IDE 写操作、编辑器跳行（决策 12）；全程只读，不写真实会话文件与项目源码。

## 1. 现状

已提交：
- d987943：[right_panel.rs](D:/MyProject/Hindsight/crates/hindsight/src/workbench/right_panel.rs) 数据 / 状态层（`RightPanelMode`、`IGNORED_DIRS`、`list_dir_on_demand`、`extract_input_nodes`、`resolve_project_from_session`、`OpenFilesByProject`，8 个测试，目前 dead_code）。
- d0943ac：v1 设计与实施方案。
- fe79957（阶段 1）：聊天三段容器几何守卫、滚动 id 契约守卫。
- a9e090a（阶段 2a）：聊天页单横条顶栏（agent / 模型 / 临时会话下拉 / 项目 / 设置 / 清空 / `[⋯]` 页面导航），聊天页去侧栏，`render_chat_tabs` 已删。
- e9eb630（阶段 2b）：顶栏面包屑分组树（懒加载全量会话 + 已收藏置顶 + 按项目折叠）替换 2a 的临时 `chat-conv-dd`。
- 163850a（阶段 2b 修正）：分组树去掉「＋ 新建会话 / 关闭对话」按钮，新建统一走顶栏 `+`（守卫 `breadcrumb_tree_has_no_new_or_close_buttons`）。
- e534a88（阶段 3 数据层）：右区六模式注册表（`RightPanelMode` / `mode_meta` / `ModeMeta` / `ModeGroup` / `RightOps` / `RightView`）+ 按会话右区状态（`RightSessionState` / `RightStateBySession`），纯逻辑、仍 dead_code，**渲染接线未做**。
- f9cf600（整窗统一自绘标题栏）：隐藏系统原生 caption；Chat 页由聊天工具栏兼任自绘栏（中间拖拽 + 右端窗口按钮）、其它页挂全宽 `window_titlebar`，合并成 1 栏（用户 2026-11-20「两行并一栏」）。
- 831328a：面包屑分组树每组默认展开、每组最多 5 条会话、超出显示「展开更多 (N)」、弹出层加高。

当前进度：阶段 1 / 2a / 2b 已完成；阶段 3 **仅数据层完成、渲染接线未做**；阶段 4–9 未开始。

与 v2 的偏差（截图里整页仍在的原因，属阶段 6 目标、当前代码仍如此）：
- `Page::initial()` 默认 `Sessions`，只有 `HINDSIGHT_START_PAGE=chat` 才进聊天页，所以冷启动仍是「全部会话」整页。
- 主 Render 用 `.when(!changes_focus && page != Page::Chat, sidebar)`，其他页面照旧挂 224 侧栏（`render_sessions_nav` / `render_memory_nav` / `render_skills_nav`）和底部 `render_page_switch` 图标条。这是按 v1 决策 13 做的，v2 作废。
- 2a 的 `[⋯]` 里 `nav(Page::…)` 跳整页、测试 `page_round_trip_keeps_active_chat_session` 基于整页往返，这两处在阶段 6 返工。
- 2a 的会话下拉 `chat-conv-dd` 已被阶段 2b 的面包屑分组树替换完成；分组树内不再放新建 / 关闭按钮。

可复用：`relative(0.6)` 相对父容器取宽；`cx.theme()` 的 Hsla 先拷成局部变量避开 E0502；无头量 bounds 用 `on_children_prepainted`（挂在具体 div 上，不能挂 AnyElement）；源码契约守卫用 `concat!` 拆字面量避免匹配自身。

## 2. 阶段 2b：面包屑分组树（B2、B2b、B17 前半、B25 会话部分）〔已完成〕

- 〔已完成 e9eb630〕用 `[ 项目 / 会话 ▾ ]` 面包屑替换 2a 的 `chat-conv-dd`。项目段是派生显示（决策 6），由当前会话 `project_path` 经 `resolve_project_from_session` 得出。
- 〔已完成〕点开才懒加载该 agent 全部会话（决策 14，不受 12 条上限），按项目分组、组内时间倒序；最上面一个「☆ 已收藏」分组（承接原会话侧栏的「已收藏」）；加载中显示占位；折叠态复用 `session_groups_collapsed`；点会话走 `open_sidebar_session_in_chat`。
- 〔已按用户 2026-11-20 反馈修正 163850a + 831328a〕分组树内**不放**「＋ 新建会话 / 关闭对话」按钮（新建统一走顶栏 `+`，点旁边即关闭；守卫 `breadcrumb_tree_has_no_new_or_close_buttons`）；每个项目组默认展开、最多展示 5 条会话，超出显示「展开更多 (剩余数)」；弹出层加高。
- 这是唯一的切会话入口（决策 18），所以要保证任何时候都能点开，940 宽下面包屑过长时会话名截断、下拉照常。
- 测试：分组计数正确、已收藏分组存在、未打开时不触发全量查询、切 agent 后分组刷新、点行后 active 会话与面包屑改变、顶栏仍单行。
- 提交「feat(chat): 阶段2b 面包屑分组树（懒加载 + 已收藏）」。

## 3. 阶段 3：左右分栏 + 右区常驻 + 模式注册表 + 按会话状态（B5、B6、B11、B13、B14、B19）〔数据层已完成，渲染接线待做〕

> 数据层已落地（e534a88）：`RightPanelMode` 六项 + `mode_meta` 注册表 + `ModeGroup`/`RightOps`/`RightView`/`ModeMeta` + 按会话 `RightSessionState`/`RightStateBySession`（模式、收起、记忆·技能筛选），纯逻辑、带单测、仍 dead_code。本阶段只做 **GPUI 渲染接线**：把这些状态和注册表接到真实的两栏布局与右区栏头上，接线后删除 `right_panel.rs` 模块级 `#![allow(dead_code)]`。

- 新布局函数替代 `chat_column_with_drawer`：外层 v_flex（顶栏 shrink_0 + h_flex flex_1 min_h_0）；左栏 `w(relative(0.4))` = 28px 栏头 + `chat_message_layer` + 输入行；右栏 `w(relative(0.6))` = 28px 栏头 + 主体，`border_l_1`；两栏 `min_w_0`。60:40 固定（决策 1）。
- 模式注册表：直接复用 `RightPanelMode::ALL` / `mode_meta(mode)` 的 `title` / `group` / `right_ops` / `view` / `state_key`（数据层已就绪，无需再扩枚举）；栏头左段遍历 `ALL` 生成纯文字项，组间按 `ModeGroup` 插竖 hairline。加新模式只加注册表一项（B19）。
- 右栏头左段：两组纯文字 + 组间竖 hairline + 当前项 2px 线（决策 17）；右段渲染当前模式的操作，溢出时折进 `[⋯]`。
- 按会话状态（决策 19）：Workbench 增加字段 `right_by_session: RightStateBySession`（数据层 e534a88 已提供该类型及 `get`/`set`/`set_mode`/`set_collapsed`）；`RightSessionState { mode, collapsed, memory_filter, skills_filter }`，新会话 `Default` = `{ Files, 展开, 空筛选→渲染层默认该会话项目 }`（决策 20）。取代 `chat_context_open` 的显隐判定。切会话时整组还原；`right_focus`（`[聚焦 ⤢]`）是临时态，不进按会话状态。
- 过渡期主体（本阶段只搭壳，不断链）：
  - 文件：占位空态 + 若有 `open_chat_file` 指定的文件，用现有预览逻辑显示该文件（阶段 4 换成树 + 查看器）。
  - 差异：占位；现有 `[差异]` 入口行为本阶段不改，阶段 7 再迁。
  - 记忆 / 技能 / 洞察 / 清理：占位「阶段 5 迁入」，原整页入口本阶段仍保留可用。
- chevron 改为切换当前会话的 `collapsed`；`open_chat_file` 改为「展开右区 + 切 Files + 记录目标文件」，不能断链。旧测试同步迁移。
- 测试：两栏不重叠不塌缩、右/左 ≈1.5；两栏头 y 与高度相同；收起后左占满、展开恢复；聚焦后右占满；六个模式逐个切换两帧不 panic、主体在右栏内；会话 1 设记忆 + 收起、会话 2 设差异，来回切换各自还原；新会话默认 Files + 展开；切模式 / 收起 / 聚焦不改左聊天滚动容器 id；chevron 与文件链接都能展开右区并切到 Files。
- 提交「feat(chat): 阶段3 左右 40:60 分栏 + 右区常驻 + 模式注册表 + 按会话状态」。

## 4. 阶段 4：文件浏览模式（B15、B16、B17、B8）

启动默认模式，必须在删除整页（阶段 6）之前完成。
- 状态 `RightPanelState`：按项目的 `expanded_dirs` 与 `dir_cache`（展开时才调用 `list_dir_on_demand` 读一次，不每帧读）、`OpenFilesByProject`（决策 5）、`active_file`、树收起态。
- 主体 = 目录树 ≈220 + 查看器 ≈488：树按需展开、忽略 `IGNORED_DIRS`（决策 4），行 id 用路径哈希；查看器只读预览，无小切换（挂法①）；从 `context_preview` 抽出 `preview_file(path, project)` 共用；已打开文件为一排小页签，切项目换成该项目自己的一组。
- 改动标记：树节点 / 已打开文件按 `detail.changes.files` 的 `path_key` 叠 `[差异]`，点击暂走现有入口，阶段 7 改为切 Diff。
- 栏头右段：项目名、`[Q]` 搜文件、`[◂]` 收树。
- 空态：无会话显示「还没有会话」+ `＋ 新建会话`；有会话无项目显示「Unknown project」+ `[Bind project]`（复用 `project_usable`）。
- 三级联动（决策 6）：切会话 / 切 agent → 项目派生 → 树重新绑定，已打开文件按项目还原。
- 测试：忽略目录不出现；展开只读一次（计数）；切项目已打开文件隔离；改动节点有标记；两种空态；行 id 稳定；树与查看器 bounds 不重叠；文件链接 `chat.rs:42` 打开并选中该文件。
- 提交「feat(chat): 阶段4 右区文件浏览（目录树 + 只读查看器）」。

## 5. 阶段 5：资料库模式迁入 + 当前会话操作（B21–B25、决策 23）

每项一个子提交（5a–5e），顺序按风险从低到高。迁入后原整页入口仍保留，到阶段 6 统一删除，保证每个子提交应用都可用。

- 公共：`set_right_mode(mode)` 承接原 `show_page` 副作用（进洞察 `reload_insights`、进记忆 `reload_memories`）并写回当前会话的 `RightSessionState.mode`；原侧栏导航改为该模式栏头右段的筛选下拉（B25），筛选值存进当前会话的 `RightSessionState`，筛选只影响列表、不改顶栏 agent（决策 21）。
- 5a 记忆（B21）：`render_memory` 主体改为「列表 ≈240 + 阅读面 ≈468」，940 宽时列表 200；筛选下拉承接 `render_memory_nav`（All Memory / User memory / 按 Agent / 按项目）+ `[⟳]`；会话第一次进入时筛选默认该会话项目。
- 5b 技能（B22）：结构同记忆，`[范围 ▾]` 承接 `render_skills_nav`。
- 5c 洞察（B23）：`render_insights` 卡片按宽度换行（708 两列、564 一列）；栏头 `[近 30 天 ▾][⟳][⤢]`。
- 5d 当前会话操作（决策 23，详情页取消）：
  - 顶栏 `[⋯]` 新增「当前会话」分组：导出 Markdown、在文件管理器显示、绑定项目、复制路径 / ID / 交接、收藏 / 取消收藏、删除（复用 `render_detail` 头部菜单的回调，远程会话不出现删除，规则不变）。
  - 不做详情替代视图、不做会话内搜索；改动由差异模式（阶段 7）、引用文件由文件模式（阶段 4）覆盖。
- 5e 清理（B24，决策 22）：`render_cleanup` 作为独立模式，`cleanup.open` 改由「当前模式 = Cleanup」决定；栏头 `[规则 ▾] 已选 N [清理]`，清理前确认行为不变。
- ⌘K：搜索面板默认页签由 `Page` 改为由当前模式映射；Sessions 结果 → 加载进左聊天；Memory / Skills 结果 → 切到对应模式并定位。
- 测试（每个子提交）：切入该模式两帧不 panic、主体在右栏内不塌缩；副作用被触发（计数或状态断言）；筛选下拉改变列表且按会话保存；`[⋯]` 当前会话各项回调与原详情页一致；清理选择计数；⌘K 映射。
- 提交「feat(right): 阶段5a–5e 记忆 / 技能 / 洞察迁入右区、当前会话操作、清理模式」。

## 6. 阶段 6：删除整页与侧栏，启动直进主界面（B3、B4、决策 15、16、18、20）

- 主 Render 只渲染：顶栏 + 左聊天 + 右功能区（或聚焦态）；删掉 `render_sidebar`、`render_sessions_nav` / `render_memory_nav` / `render_skills_nav` 的侧栏外壳、`render_page_switch` 图标条及整页分派分支。
- 删除会话整页：`render_session_list` 与 `render_detail` 不再挂载；头部菜单回调已在 5d 挪进 `[⋯]`，其余无引用代码删除（`changes_focus` 改为右区聚焦）。
- 删除 `Page` 枚举、`Page::initial()`、`HINDSIGHT_START_PAGE`、`show_page`（调用点全部改 `set_right_mode` 或加载进左聊天）。
- 启动：直接主界面；左聊天加载所选 agent 最近一条会话，没有则空白新会话；右区按该会话状态（新会话为 Files），文件浏览按阶段 4 空态处理。
- 顶栏：`[⋯]` 去掉页面导航，保留「当前会话」分组 + 连接设置、清空当前会话、刷新全部；新增 `[⚙]` 调 `open_settings`（独立窗口不变，决策 16）；原 `chat-settings` / `chat-clear` 按钮并入这两处，顶栏仍单行；刷新进行中显示小转圈。
- 返工 2a：删除 `page_round_trip_keeps_active_chat_session` 与 `page_label`，改为「切模式往返（文件 → 记忆 → 文件）active 会话与 agent 不变」。
- 测试：源码契约守卫——主 Render 不再出现侧栏 / 图标条 / 会话列表 / 详情整页渲染调用；冷启动后无侧栏 bounds、主区宽度 = 视口宽度、新会话右区 = Files；`[⚙]` 触发设置窗口；`[⋯]` 不含页面项。
- 提交「refactor: 阶段6 删除整页切换、侧栏与会话整页，启动直进主界面」。

## 7. 阶段 7：差异模式（B7、B9、B10、B12）

- 复用 [changes_view.rs](D:/MyProject/Hindsight/crates/hindsight/src/workbench/changes_view.rs) 的 `side_by_side_body` 与 `panel.merged` / `MergedView::Full`；按当前会话后台 `open_detail` 准备 `detail.changes`，加载中占位。差异模式顶部按文件列出本会话改动（承接原改动面板）。
- 右区 708 每侧 354 ≥ `MIN_SIDE_WIDTH`(300) 并排；不足退回内联或提示 `[聚焦 ⤢]`。
- 所有 `[差异]` 入口（树标记、改动卡、文件链接）统一切到 Diff 并定位（挂法①）。
- `[跳回消息]`：change 的 seq / msg_ix 映射到聊天消息索引；先写映射测试，失败退化为跳最近一轮。
- 测试：708 并排、564 内联、聚焦后并排；各入口切到 Diff；文件列表与原改动面板一致；映射用例。
- 提交「feat(right): 阶段7 差异模式（并排 / 内联自适应）」。

## 8. 阶段 8：左栏头输入节点条（B18）

- `extract_input_nodes(messages, 12)` 生成节点条，横向常驻左栏头，>12 轮折叠，浮层看全部（决策 7）；点节点滚到该轮并短暂高亮，消息流不折叠（决策 8）。
- 风险：先确认 `ScrollHandle` 能否 `scroll_to_item`，不行用子元素 bounds 算偏移；浮层开合不改消息容器 id。
- 测试：节点数 = 用户输入轮数、>12 出现折叠入口、点击后偏移指向目标轮、浮层前后 id 不变、栏头高仍 28。
- 提交「feat(chat): 阶段8 左栏头输入节点条 + 浮层」。

## 9. 阶段 9：键盘、窄窗口与收尾

- Esc 顺序：节点浮层 → 聚焦 → 差异模式（回到该会话上一个模式）。
- 底部左右不对称（决策 9）；940×620 下六个模式全流程可用，无叠字、滚动失效、header 消失。
- 清理：去掉 right_panel.rs 的 `#![allow(dead_code)]`；删除不再使用的旧 drawer 分支与死代码；同步 `DESIGN.md`（页面结构、栏头语言、模式列表）。
- 验证：设计文档「验证要求」全部自动化 + 无头回归；人工视觉清单（冷启动、六个模式栏头、1180 / 940、浅色 / 深色、150% 缩放、多会话 / 多项目 / 多 agent 切换时右区按会话还原、`[⚙]` 设置窗口、`[⋯]` 当前会话操作）。
- 提交「chore: B 方案 v2 收尾与验证」。

## 10. 风险与回滚

- 底盘翻车（叠字、滚动、header 消失）：阶段 1 守卫 + 每个模式迁入时的 bounds 守卫兜底；每阶段 / 子阶段单独提交，出问题 `git revert` 该提交。
- 整页函数依赖整窗宽度与侧栏状态：迁入时逐个检查高度链（父 flex、`min_h_0`、`min_w_0`）和内部写死宽度；先迁结构最简单的记忆，验证套路后再迁其他。
- 删除详情页时漏掉头部操作：5d 前先列出 `render_detail` 头部按钮与菜单项清单，逐项在 `[⋯]` 对照测试；阶段 6 删除前清单必须全部有去处。
- 删除 `Page` 牵连面大（搜索、键盘、设置、清理、测试）：放在阶段 6 集中做，之前阶段新老入口并存，保证可回退。
- 按会话状态膨胀：`right_by_session` 只存打开过的会话，会话关闭时一并清掉。
- 目录读取性能：只按需读、缓存、单目录条目上限、忽略大目录。
- 差异数据依赖 `open_detail`：后台准备，不阻塞聊天。
- GUI 视觉无法在 CI 自动验收：每阶段结束人工复核并记入提交说明。
