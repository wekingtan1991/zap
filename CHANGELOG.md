# Changelog

格式参考 [Keep a Changelog](https://keepachangelog.com/)；版本号语义化（0.x 阶段以功能批次推进）。
每版的完整提交明细见对应 tag 的 GitHub Releases 页。

## [Unreleased]

### 性能

- **主线程与锁收敛（#25）**：`open_item` 由同步命令改为 `async fn` + 阻塞线程池——ShellExecute（opener）、窗口激活的 SendMessage、剪贴板点查（要抢共享连接锁）此前全压在主线程消息泵上，共享连接被大图入库或账号库复制占住时点击只能排队，表现为「点了没反应」；现主线程只做 IPC 调度，返回值与错误文案不变（前端 toast 路径不变）。`shortcuts_list` 一并改 async（实读为 RwLock 读 + Arc 克隆，不碰 DB；入参由 `State` 换 `AppHandle` 以保住「前端拿裸数组」的线协议，前端零改动）
- **共享连接锁纪律（#25）**：`SearchEngine::conn()` 出口改为带计时的守卫——等锁时长在拿到锁时记、持有时长在释放时记，等锁 ≥ 50ms 或持锁 ≥ 200ms 落一行 `[W] clip_lock wait_ms=.. hold_ms=..`。此前只有搜索与空面板呼出路径（#21）记了等待时长，命令层点击与账号库动作没有现场可查
- **账号库复制两段式（#25）**：复制与解密类动作改为「锁内只取密文/字段 → 释放锁 → DPAPI 解密与剪贴板复制 → 再短锁刷一次最近使用」；剪贴板写入退避最长约 370ms，锁内做会把共享连接按住 370ms，期间搜索与其它点击全部排队。写类动作（pin/delete/url）与错误文案不变；密码延时清空的序列号仍在 bump 之后取，顺序语义不变

## [0.21.0] — 2026-12-16

### 性能

- **窗口源超时与后台快照（#24）**：窗口枚举移出搜索热路径——`zap-winsys` 后台线程启动即产首份快照、之后每 1.5s 周期刷新；搜索只短读克隆 `Arc` 快照（不再跨 `EnumWindows`/`GetWindowTextW` 持快照锁，首份未就绪返回空、不 join 枚举）。枚举只收集句柄，逐窗口在锁外探查，整轮 80ms / 单窗口 20ms 双重预算：`IsHungAppWindow` 跳过无响应窗口，窗口级超时丢弃结果不重试；整轮超预算时已有旧快照则回退旧快照（stale），首份快照未成则保留已完成 partial（空不发布）。跨进程标题读取保留 `GetWindowTextW`（内核缓存标题，实测目标 WndProc 阻塞时仍 1–5ms；`SendMessageTimeoutW(WM_GETTEXT)` 等满超时且受 UIPI 影响，未采用）。PID→进程名缓存加 5s TTL（过期重解析防 PID 复用，慢路径不持锁、超 4096 清空）。匹配/排序/激活/粘贴不变；`perf winsys` 扩展 `fresh`/`skipped`/`budget_hit`/`kept_old`/`swap_ms`/`read_wait_us`；smoke 新增 S3b 多窗口搜索阶段；`docs/diagnostics.md` 补充 §2.3 与线程说明
- **应用索引增量与就绪态（#23）**：呼出面板不再触发应用全量重扫。后台 `zap-app-index` 协调线程随启动先挂开始菜单目录监听（`ReadDirectoryChangesW`，`zap-app-watch`）再首扫；变化事件去抖 300ms 后只对开始菜单 `.lnk` 描述做增量对账（复用未变条目的拼音 forms 与图标键，无变化不发布不清理），监听不健康时退化为 10 秒低频对账，5 分钟一次全量兜底（UWP AppsFolder COM 枚举仅在首扫与全量）。索引以 `Arc` 快照短写锁发布、搜索短读克隆；图标表独立、后台 `zap-app-icons` 单飞回填不深拷贝条目，刷新期间搜索无写锁长等待；prune 只在索引实际变化时运行。COM 生命周期修正为协调线程与图标线程各初始化一次并配对 `CoUninitialize`（COM 对象函数内先释放）。图标失败写 `.fail` 负缓存（1 小时起指数退避、封顶 24 小时，跨会话跳过）。新增 `app_index_state` 命令暴露 `warming/ready` 与条目数，首扫未完成时空结果提示「索引中」并于就绪后自动重搜；`docs/diagnostics.md` 补充 `apps_reconcile`、`apps_refresh.changed`、`icon_backfill.skipped` 与线程说明
- **搜索首屏与分源预算（#22）**：`search` 改为「快批 + 慢批补发」。`apps` / `clipboard` 保持内联首屏，`files` 预算 150ms、`winsys` 80ms、其余非 DB 源默认 50ms；超时源快批返回空并在固定 4 线程池后台继续，完成后经 `zap://search-partial` 补发按注册序合并的完整有序快照。新击键遇到占用中的慢源直接跳过、不排队不等待，慢源不阻塞后续击键；无 `requestId` 的旧前端走兼容单次路径（等齐所有源、不发事件）。前端按 `requestId` 丢弃过期回执与慢批，慢批按快照位次插入新条目（已有行相对顺序与按 `id` 保持的选中项不变、不重复）；搜索以窗口可见性为门控，隐藏清空 query 后不再发请求，挂载用 `isVisible()` 兼容重载。剪贴板打分按 `(rowid, head)` 缓存 `MatchForms`（300 行 debug 冷 7.30ms / 热均 4.22ms），非 ASCII query 跳过拼音匹配档；`SearchItem` 线协议、排序/固定/启动加权/拼音召回不变，`docs/diagnostics.md` 补充分源预算、慢批事件与 `perf search_slow` 字段

### 诊断

- **搜索与卡死的可观测性（#21）**：`zap.log` 新增 `perf` 行——每次搜索按源记耗时（probe / 各源 / join / clip 锁等待与持有 / 总耗时），并记录应用索引刷新、UWP COM 枚举、图标补齐、窗口快照与空面板呼出；默认 1/10 采样、慢请求阈值（100ms）保底，热路径只做有界入队、由后台线程落盘（格式化+入队约 11µs/次，不足 P95 的 0.1%）；日志只记 query 长度，不记原文、剪贴板内容与路径。前端 dev 模式输出 `[zap] search perf`（invoke → 回执 → DOM commit）。新增 `docs/diagnostics.md`：字段表、采样开关（`ZAP_PERF_SAMPLE` / `ZAP_PERF_SLOW_MS`）与 Windows dump 采集/线程排查指引

### 修复

- **开始菜单监听空转导致 CPU 占满（#23 回归）**：`ReadDirectoryChangesW` 异步调用返回非零仅表示请求已成功排队，原实现误判为「同步完成→目录有变化」，静置目录也会以数万次/秒返回 `Changed`：监听线程占满 CPU 并触发无休止的增量对账，反复申请内核通知缓冲最终耗尽系统资源（`0x800705AA`），连带拖慢整机与搜索。改为排队后等待完成事件并取 `GetOverlappedResult` 结果，仅真实完成才报变化；新增「静置目录不产生伪事件」单测
- **窗口快照循环慢刷新不自旋（#24）**：`snapshot_loop` 原先在刷新耗时超过 1.5s 时把等待时间算成 0 直接 `continue`，慢枚举一旦触发就退化成无休眠忙循环并持续抢桌面锁；改为每轮刷新结束后固定等待一个周期，新增回归单测

## [0.20.2] — 2026-11-24

### 修复

- **Docker Desktop 等经典程序可被搜到**：应用索引的 UWP/AppsFolder 扫描原先只收录 AUMID 带 `!` 的商店包，理由是「桌面程序已由开始菜单 .lnk 覆盖」。但 Docker Desktop 这类程序只注册在 AppsFolder、开始菜单没有 .lnk（本机 `Start Menu\Programs\docker-desktop` 为空目录），两个来源同时落空 → 搜 `docker` 无结果。现放开该过滤，AppsFolder 中的经典注册项一并收录（同名 .lnk 条目按名去重、卸载器照旧跳过）；后台图标补齐随之补上这批条目的图标。附本机冒烟测试锁住该行为。

## [0.20.1] — 2026-11-10

### 界面

- **文本工具折叠浮窗与可编辑粘贴区**：结果行改为单行折叠，仅在真实溢出（ResizeObserver 检测）时出现展开钮，点开全文浮窗可看字符/字节数并复制全文；新增可编辑「粘贴内容」输入框（`field-sizing` 自增到顶后内滚，框内粘贴走原生光标位），删掉语义串味的「已换算」状态条并把字节数迁到卡标题右侧。浮窗复用对话框骨架，接 Esc 互斥与焦点管理
- **文本工具结果行收口**：UUID 行补齐与其它结果行同宽的 92px 标签槽（左边界不再跑偏），并接入溢出检测与全文浮窗，窄面板下长 UUID 不再只能靠 `title` 偷看；卡片圆角从 10px 孤值收进 `--radius` 令牌族，同时在本视图内把复用的 `json.css` 状态条圆角拉齐（公共规则不动，JSON 工作台零变化）。卡片单列布局保持不变
- **端口页标题与浮动表头重做**：列标题不再套对话框亮底（新增 `--zap-thead-bg`，深色/浅色/两档亚克力全覆盖），改为面板同系实色，只在真正滚动吸附时由投影表达「浮起」；消除不滚也像贴了块弹窗的观感、以及 8px 间距带来的表头上跳。端口页标题字号与字重提一档，表头文字对齐正文可读性。作用域限定 `.zap-ports-panel`，公共 `PanelHeader` 与其它子页零变化

### 修复

- **检查更新结果统一走 toast**：替换设置页行内截断小字与 msg 通道，手动检查命中后清掉静默挂起提示标记

## [0.20.0] — 2026-11-09

### 安全：信任边界与账号库明文链路

- **导入/导出路径统一走 pathguard**：强制绝对路径、扩展名白名单、拒绝系统/启动/自身数据目录、导入 64 MiB 上限，5 处 fs 落点全部接入。此前前端传来的路径直接进 `fs::write` / `read_to_string`，后端零校验——被篡改的 IPC 参数可读写任意位置
- **禁区比较改用规范化真实路径**：纯词法比较可被 Windows verbatim 前缀（`\\?\`）、8.3 短名与 junction 绕过。现导入规范化整路径、导出规范化父目录后拼回文件名、目标已存在时整路径规范化（堵 junction 覆盖窗口），禁区根同样 canonicalize，两侧同形态再按组件比较；`validate` 把规范化路径返回给调用方，消除「校验用别名、IO 用真身」的窗口
- **Everything 托管链的命令注入面收口**：PowerShell 单引号加倍转义、cmd 路径 `%` 加倍并关闭延迟展开（补 `O'Brien` / `100%work` 两条单测）；admin 提权前复核应用索引来源；`explorer /select` 拒非法字符
- **账号库明文出口收窄**：快瞄浮层补 `onCopy` / `onCut` / `onDragStart` 拦截；智能导入的密码字段掩码显示，解析成功即抹除原文

### 修复：账号库与交互正确性

- **异步取数在途切走视图时丢弃过期响应（含解密明文）**：`useVaultActions` 加视图引用镜像（渲染期同步 ref，不用 effect——后者晚一帧，慢盘或 IPC 排队时仍会漏判）。此前慢响应回来会把用户已切走的详情/快瞄/表单硬拽回界面，明文跟着重新出现
- **置顶不再翻转两次**：`pinCurrent` 把 `invoke` 移出 `setState` updater，消除 StrictMode 双调导致的副作用重复执行
- **连点保存不再创建重复账号**：`VaultFormView` 加保存门控
- **设置页加载失败不再是永久空壳**：`SettingsView` 渲染错误态 + 重试按钮
- **更新状态不再被静默检查冲掉**：`useUpdater` 用 `statusRef` 统一状态写口，「下载中」不会被后台检查改回「可下载」
- **裸 await 与定时器泄漏**：`StageView` 的 dialog await 收进 try、只在键盘导航时补位（此前鼠标扫过列表也会触发滚动，内容在光标下漂移），`ClipImagePreview` 的 saveAs 全程 try，三处反馈定时器补 cleanup
- **Rust 排序不再可能 panic**：两处 `partial_cmp().unwrap()` 改 `unwrap_or(Ordering::Equal)`（NaN 分数不再炸掉整次搜索）

### 搜索与图标

- **应用图标按需传输**：条目不再随每次 search 全量重传 base64 data URL，改为只带 `icon_key`（u64 走十进制串过线，防 JS 53 位截断），前端按键经新命令 `app_icons` 拉取并进会话级缓存（in-flight 去重、不缓存负值——后台补齐后下次搜索自然可见）。缓存命中后击键路径零图标流量。中转站图标与剪贴板图片缩略图属内容本体，刻意不改
- **子序列假命中不再召回**：`score_plain` 子序列档原按 50-gap 计分且 gap 无上限，剪贴板粘贴全文这类长文本对任意 query 几乎必有逐字散布的假命中，与强相关条目混排。现加跨度判据（命中跨度 ≤ query 长度 3 倍），自适应长短 query；中文拼音子序列与首字母前缀不受影响。真机混排改善已验（2026-11-08）

### 内部结构（零行为变化）

- **四个大文件按域拆分**：engine 域 facade 外移、vault action 拆成动作函数表、stagedrop 1349 行按四块物理分块、`App.tsx` 的类型/错误边界/子视图渲染外移（1203 → 993 行）。子视图用普通函数返回 ReactElement，不增 fiber 层级、不动焦点与 Esc 栈；新增 4 条回归测试锁住 10 个视图分支与 props 未串位
- **搜索热路径立项后关闭**：锁外打分的 spec 与决策闸门留档 `docs/design-search-hotpath.md`，实读后判定收益不足（needs_conn 仅 2 个插件、锁在循环内逐个加放、watcher 独立连接不抢锁、打分池上限 300 行），撤销闸门不实施，并写明重开条件

### 工程与测试

- **Release 四件套校验脚本化**：`pnpm release:verify <tag>` 一次跑完四道（四资产齐 / sha256 对实包 / latest.json 内容 / 签名与公钥 key id 配对），v0.19.0 补验全过
- **敏感信息扫描补服务端兜底**：原先只挂本机 pre-push，网页端提交与直推 tag 绕得过；现 CI 也跑同一套
- **并行插件测试改会合证明**：原判据是紧挂钟上界（`elapsed < 135ms`），CI 负载下被拖到 199ms 假红。改为两探针在会合门上相遇才放行、超时即判负，证明的是「两路同时在跑」而非「跑得够快」；变异验证确认非空断言
- **持续质量门本轮实跑**：L3 冒烟九阶段 9/9 全绿（180.0s，smoke 实例隔离）；L2 性能门 `bench` 跑完、`compare` 因发版机双峰采样噪声 4 项超阈（同一二进制连跑中位翻面 ±68%，11 项 p10 全部落在基线 0.93–1.09、被拦路径代码零变更），经拍板按噪声注记放行，基准协议下周期整改

## [0.19.0] — 2026-11-07

> 补记：本版发布时未转正 CHANGELOG（bump 提交只改了版本号与发版清单）。原 `[Unreleased]` 两条与当版漏记的用户可见变更，于 2026-11-09 备版 0.20.0 时一并归档到此。

### 交互：落区条邻近角出条

- **拖近停靠角才弹，文字拖拽全程静音**：检测信号 `SysDragImage` 的语义是「带拖影的 OLE 拖拽会话」，与内容无关——浏览器拖选中文字同样会弹条，而内容在出条前不可知。故出条不问内容、只问去向：会话开始只记账，光标距停靠角细条矩形 ≤200px 出条、≥260px 撤条（逻辑像素随显示器缩放，双阈值迟滞带防边界徘徊闪灼），OLE 悬停直接视为在角。起点在角附近当场出条，观感同旧版；去抖/驻留/左键保活/拖出门/视图压制全不变，前端事件零改动
- **Drop 效果按实收内容分流**：文字 move 拖拽松手在条上时，源应用原会收到 `DROPEFFECT_COPY`（Drop 无条件设置），误判目标已接管而假报「已复制」。现按实收 paths 分流——空报 `NONE`、有文件报 `COPY`，与 `DragEnter`/`DragOver` 同口径；文件拖拽路径零变化

### 修复

- **超级面板 Ctrl+C 注入补齐返回值校验**：`inject_ctrl_c` 现返回 `SendInput` 是否 4 个事件全部注入成功，口径对齐 `winsys::send_ctrl_v`；注入被前台锁/权限层拦截时单独留一行 warn，超时日志带出「注入成功/失败」，可区分「注入被挡」与「前台没选中内容」。**不提前返回**——`sent<4` 的部分注入仍可能已触发复制，跳过轮询会漏掉恢复现场，行为保持不变
- **测试稳定性**：`db.rs` 两处数据库测试改用 `fresh_dir()` 在**开头**清场。原先只在测试末尾清，断言失败或进程被中断会留下已迁移的脏库；Windows 复用 PID 时下次运行撞上旧表而 panic，形成「失败留脏 → 撞脏再失败」的循环（2026-11-06 pre-push 实证）。新增回归单测锁住「临时目录每次都干净」

### 工程：持续质量门与发版闸

- **Criterion 分层基准落地**：matching/db 纯层可从 benches 引用；配套 smoke 隔离实例（identifier `com.ais.zap.smoke`，与生产数据物理隔离）、CDP 端到端实测、基线/回归判定工具链（`pnpm bench` / `bench:compare` / `bench:e2e`）
- **L3 稳定冒烟九阶段**：冷启动×3 / toggle 路径×3+风暴×50 / 搜索 200 键 / 剪贴板翻滚 50 条 / 大图 36MB / kill→重启 / 坏库软着陆 / 日志 [E] 清点，入发版清单
- **发版闸**：tag 所指 commit 的 ci 结论非 success 一律拒发（被取消、仍在跑、从未跑过都算不过，fail-closed）。此前这道约束只靠自觉——11-05 的 `6791a57` ci=failure，当晚 v0.17.0 的 tag 照样发版成功

## [0.18.0] — 2026-11-06

### 交互：主面板工具 Dock 常驻

- **入口迁出结果列表**：插件入口行原先混在列表里（空面板组装与「无强命中」兜底两处 append），空态呼出时占掉 5–6 行黄金地产（最近剪贴板与常用应用被挤走）。现改为结果区与底栏之间的**常驻 Dock 细条**，列表回归纯内容，空态与搜索态位置恒定不闪变
- **入口与内容按数据来源分离**：后端新增 `tool_entries` 命令，只收启用插件的 `fallback_entry()`，并附带 `PluginMeta.title/entries`（chip 短名与悬停提示的入口词都随插件声明走，前端不硬编码）；`engine.search` 两处 append 与 `has_strong` 兜底判定一并删除。**不按 kind 拆分**——`probe`/`detect` 产出的 json/tool/port/info 是内容动作行，原样留在列表
- **Dock 行为**：chip 图标色复用 badge variant 语义色（含浅色主题覆盖，不新造色值）；点击走既有 `runItem` 分发（stage 的 `openStage`、cmd 的 `runCommand`、json/tool/port 工作台 activate 全在其上）；停用插件不出现，超过 8 个收进「⋯」溢出菜单；全部按钮 `tabIndex=-1` 且不绑 keydown，**零新增键盘组合键**
- **底栏**撤掉「json/tool 搜索工具」提示（入口已由常驻 Dock 承担），问号帮助的次级操作说明保留

### 新功能：拖拽出（条目按住拖给任意应用）

- **前端自判拖拽意图**（mousedown + 6px 阈值），不赌 HTML5 drag；click 抑制器防快速甩动误回贴，窗口级 blur / pointercancel 清态，新按下先清旧监听
- **Rust 主线程 DoDragDrop**（`IDropSource` + `OleInitialize` + `ReleaseCapture`）；文本走自有 `IDataObject` 的 CF_UNICODETEXT 纯文字载荷（编辑器/聊天框松手即插入文字，不产生临时文件），图片与中转站文件走 Shell CF_HDROP
- **会话门**：`DRAG_OUT_ACTIVE` 短路 stagedrop 轮询、自有 `IDropTarget` 与前端拖入回环
- **面板生命周期**：拖出期间隐藏面板，取消（effect=0）原位复现，成功落地保持隐藏
- 同步 `docs/design-drag-out.md` v3.1、PoC 探针（`drag_out_probe`）与 4 条 `dragOut` 回归测试（含「blur 捕获阶段确实会到达 window」的探针，防假通过）

### 修复：Everything 托管链（2026-11-06 真机实证）

- **启用入口卡死（根因）**：`launch_elevated()` 用 `Start-Process -Verb RunAs -Wait`，而 `-Wait` 等的是提权启动的**进程树**——批处理里 `start` 出来的 `Everything.exe` 是常驻后台进程，于是外层 shell 永不退出、`everything_setup` 命令挂死，前端随之锁死（busy 挡住所有条目、hold 让面板失焦不隐、占位行跨呼出残留）。改为只发起提权不等待，就绪检测交既有 `wait_running(20s)` 轮询；UAC 取消改用 `ErrorActionPreference=Stop` + `try/catch exit 1` 保住非零退出码判定
- **前端不再有死状态**：hold 与 busy 一律走 `finally` 释放；面板隐藏即视为放弃等待（在途回执不回写列表、代次作废），下次呼出能正常重新搜索
- **hold 窗口精确化**：后端在 UAC 阶段结束（授权或取消）即发事件，前端收到立刻释放 hold——hold 从此只守 UAC 抢焦点那几秒，下载与轮询期间面板可正常失焦即隐
- **下载预算封顶**：官网解析页 10s、单 zip 30s、整轮 90s；且只下载哈希表内的版本（表外版本校验必拒，先下再拒纯浪费流量与时间），表外版本单列出来提示手动安装
- **状态映射不再误导**：`running_no_http`（Everything 已起、只是 HTTP 未就绪）此前被当作失败并显示天书文案，现单列一条说明现状；占位文案按状态分支——已安装说「正在启动已就绪的 Everything」，未安装才说「正在下载约 2MB」
- **版本解锁**：哈希表补 `1.4.1.1032`（官网稳定版此前已到 1032，表里只有 1028，用户永远装不上最新版），哈希取自官网同名 `.sha256` 文件并与既有条目逐字符核对；内置兜底版本表同步精简为表内版本
- **链路可观测**：`setup()`/`download()` 补关键节点日志（开始 / 下载中 / 校验通过 / 哈希不匹配 / HTTP 错误 / 跳过表外版本 / 提权发起与失败 / 已就绪 / HTTP 未就绪）——此前整条托管链在 zap.log 里零记录

### 视觉

- **结果行类型胶囊常驻行首**：图标与胶囊由二选一改为并存（kindUi 胶囊 48px 对齐列 + 图标跟排），剪贴板等无图标行视觉不变，统一分类辨识

### 发布工程

- 四处版本号同步 0.17.0 → 0.18.0（package.json / tauri.conf.json / Cargo.toml / Cargo.lock）
- 发版清单修正：原「主面板四角停靠」实为「落区条四角停靠」（主面板为固定 720×480 定位，无停靠角设置；窗口贴靠仍是未实现的挂起特性）——改主体并从「启动与呼出」归组至「拖拽与中转站」

## [0.17.0] — 2026-11-05

### 无障碍与交互（2026-11-05 续批）

- **读屏与键盘**：主面板结果列表与中转站列表补 `combobox`/`listbox`/`option` 语义及 `aria-activedescendant`，免焦点键盘面对屏幕阅读器可见；三个自绘弹窗补 `aria-labelledby` 与焦点陷阱（初焦 / Tab 困笼 / 关闭回焦）；右键菜单补 `menu`/`menuitem`、打开聚焦首项、菜单内方向键循环、Esc 回焦输入框。顺路收口分区标题 heading、更新进度条 progressbar、错误 role=alert、Select 关联 Label、合并计数 aria-live 等。零键盘面行为改动、零新增组合键
- **视觉与措辞**：logo 磁贴品牌色收进 `--zap-logo-*` 令牌（浅色主题保留琥珀渐变，近黑图标对比度过 3:1）；用户可见「阅后即焚」改「延时清空」（实为延时清除、复制新内容即放弃），中转站反馈「已置顶」改「已固定」，全站同义词按域维持现状

### 评审修复（2026-11-04 二十人多轮评审 + Round 2 互验落地批）

- **正确性与隐私**：账号库复制类动作失败即止步——回填/取图任一失败不再照旧注入 Ctrl+V 把旧剪贴板内容贴进前台窗口（`paste_bg`/图片分支两处）；详情页「网址」行一键复制此前并未复制（前端假亮 ✓），新增 `url_copy` 动作真写剪贴板；账号库删除同步失效密码集（已删密码不再永久抑制剪贴板入库）；密码防护改逐行解密、单行密文损坏不再放大成整个防护集为空；watcher 的密码历史清除/入库/保留淘汰三处静默失败留痕 zap.log
- **稳定性**：数据库迁移失败不再静默继续（上传播走坏库隔离重建）；打开损坏/恶意备份文件（非 12 字节 nonce）报错而非 panic=abort 崩进程；备份导出改两段式——锁内只捞密文行，DPAPI 解密与 60 万轮 PBKDF2 全部移出连接锁（导出期间不再挡剪贴板收录与击键搜索）；`OpenProcess` 句柄泄漏修复（常驻内核句柄无界累积）；三处 `CoInitializeEx` 按 COM 契约配对收尾（S_OK 与 S_FALSE）；三个窗口 Alt+F4 改隐藏不再制造半死态
- **线协议**：`vault_get` 位置七元组改 `VaultRecord` 命名字段结构体（字段调换不再可能把密码静默填成网址），前端按键取值带类型
- **前端反馈链**：呼出首帧先出列表再探测 Everything（未装用户不再被端口探测扣住第一帧）；超级面板动作 ✓ 改执行成功后点亮、失败 toast（该窗口补挂反馈通道）；快瞄浮层 30 秒计时器不再随父级渲染无限重置
- **发布工程**：release.yml 出包前与 CI 同面重跑 fmt/clippy/vitest/check:kb/版本一致性（tag 可绕过 CI 直打，必须自设门）；ci.yml 并发取消；pre-push 补 Rust 单测；`.gitignore` 收编 `.tmp-*`
- **文档**：README 架构速览对齐现状、隐私表述如实化（不上传个人数据，外联三处逐条列出）、功能表补中转站；SECURITY.md 同步；`components.json` css 路径修正；发版清单补私钥公钥配对手验步骤
- **测试基建**：vault 并行内存库与全局形态缓存的跨测试污染串行化；写真剪贴板断言三级应对（瞬时重试/系统级卡死跳过）；settings 白名单安全闸门直接测试；`AppSettingsDto` serde 键集快照测试；备份恢复恶意 nonce 回归测试
- **缓办批与拍板项（11-05 续批）**：可执行类图标缓存键入 mtime + 2048 上限整体清空；`stage commit_add` 事务失败留痕并回滚整批；`vault_last_export_at` / `everything_ensure` 取设置压进阻塞线程，不再占用 tokio worker；透明效果 toggle 只做即时预览、落库随 `save_settings` 且失败回退；开机自启勾选未被用户改动时不再回写注册表；文件夹条目点击改 explorer 直开（原 open crate 目录分支在本机静默失效）

### 安全与工程

- **敏感信息治理**：测试夹具统一为 RFC 2606 保留域、RFC 5737 文档网段、138/139 测试号段等常用范例，并加「禁止贴真实账号文本」注释；新增 `check:secrets` 通用规则扫描（14 类凭证特征 + 常用范例白名单）接入 pre-push；`.gitignore` 补齐本地数据库、凭证文件、覆盖率与打包/签名产物，评审档案目录不再误入库
- **依赖与 CI**：`pnpm/action-setup` 4.0.0 → 6.1.0（消除 Node.js 20 弃用告警）；`@vitejs/plugin-react` 6.1.2 → 6.2.0；移除四个零引用 npm 包装包；dependabot 对 0.x 依赖的跨 minor 破坏性跨度改为人工评估，同 minor 的 patch 仍自动提

## [0.16.0] — 2026-11-02

### 功能

- **图片预览缩放**（中转站图片预览面板）：滚轮以光标为锚点缩放（光标下图像点不动）、操作条尾 −/百分比/＋（百分比标签即「回适应」重置钮）、放大后左键拖拽平移（边界 no-gap 夹紧——图不出舞台、不留缝）、双击回完全展示；倍率以完全展示为 1 倍，下限=完全展示（此时恒居中、不可平移）、上限 8×；缩放数学抽纯函数 `clipimg/zoom.ts` 配 8 项单测
- **链接清洗**（文本工具）：粘贴带追踪参数的链接即识别，识别条目内联给清洗后预览，工作台「链接清洗」卡给完整可复制版本——去 `utm_*` / `share_*` 前缀与广告/分享链高频追踪键（gclid、fbclid、yclid、spm、spm_id_from、vd_source、chksm 等；小红书 xsec_token、微信 __biz 等功能性参数刻意保留）；工具内另有「文本清洗」卡：去零宽字符、弯引号转半角（无得清一律不出卡）

### 修复

- 设置页保存成功后 Esc 仍弹「未保存」确认：脏态基线 useRef 写入不触发渲染、dirty 渲染期派生在零 setState 的干净保存上全 bail out 吃旧帧恒脏——基线改 state 驱动重渲
- UI 排版专项审计 P1×3+P2×4 修复批：硬编码色收令牌（琥珀高亮、stage 失效标签红）、灰阶三档与字号五档收敛成文 tokens.css、原生 button focus ring 兜底、px 溢出与圆角收敛

## [0.15.0] — 2026-11-01

### 依赖与发布工程

- 依赖批量升级（dependabot 九 PR 内容合入八）：Actions 钉版 SHA 升级（checkout v7.0.1 / setup-node v7.1.0 / upload-artifact v7.0.2）；**Cargo 加密栈整族对齐 digest 0.11**（sha1/sha2/hmac/md-5/pbkdf2——digest 0.10 与 0.11 的 trait 生态不互通，单包 PR 不可合必须整族同升，TOTP 官方向量与备份加解密回环测试验证）；arboard 3.7 / clipboard-master 4.1 与 tauri 插件四件；npm 组十二件（react 19.3.1 / vite 8.3.5 / @tauri-apps api·cli 2.12.4 / lucide-react 等）；windows-core 0.62→0.100 跨版刻意未合（牵动全部 Win32 调用，单独评估）
- 键盘面纪律自检（`pnpm check:kb`）接线 pre-push 钩子，白名单随备份域迁移更新——消除「CI 在 master 红、本地全绿」的门槛不对称

### 界面

- 设置页十二分区由分隔线改轻卡片：`--zap-w-04` 底 + `--zap-w-08` 描边 + 12px 圆角（与 vault 行卡同参数族），分区扫视定位更清晰；备份分区一并收编进共享 Section 壳
- 设置页保存成功反馈改全局 toast（与全应用反馈形式统一，行内「已保存 ✓」退役；字段级校验错误保持行内）

## [0.14.0] — 2026-11-01

### 评审修复（2026-10-29 十角色三轮交叉评审落地批，P0×3 + P1×20 + P2×18 全部落地）

- **进程软着陆**：panic hook 死因留痕（zap.log）；坏库隔离重建继续启动（不再「手删库连账号库一起丢」）；账号库备份提醒（上次导出时间 + 30 天警示）
- **首启引导**：首装自动呼出一次面板；托盘 tooltip 动态化（正常态显示呼出热键 / 热键被占用时告警并可点击呼出）
- **分发信任**：Release 附安装包 SHA256 并写入 release notes
- **键盘面纪律 v2**：右键菜单键盘面迁窗口捕获（第四次同根因收口）、合并键盘面补视图守卫、全项目 Esc 面板补 IME 卫兵、CI 新增键盘面自检（`pnpm check:kb`）
- **存储收口**：文本单条 1MB 上限、搜索评分改读物化列（head/nl_count，迁移器 v2）、图片 256MB 字节预算双阈值淘汰、synchronous=NORMAL + 退出 WAL checkpoint、保留条数后端 clamp
- **主线程写路径**：open_item 文本两段式、启动计数挪 spawn_blocking、save_settings 单事务、busy_timeout 显式 1500ms
- **安全**：剪贴板入库前与账号库密码集比对（浏览器密码管理器复制的密码不再入库）+ 单条删除/清空补救；用户名/备注/超级面板复制统一切受保护通道（不进 Win+V）；焚除窗口内快速粘贴跳过；Everything HTTP 服务加 Basic Auth + seed_ini 改只补缺（不再复活用户手动关闭的服务）
- **可靠性**：关键失败落 zap.log（[E]/[W] 级别 + 启动诊断行，capture.log 并入）；剪贴板监听线程自愈 respawn（3 次退避）
- **交互**：合并模式非 clip 行禁用态与入口收敛；工具面板 Ctrl+V 改常驻监听（空态指引恒真）；账号库行右键菜单 + 详情页「打开网址」按钮；超级面板恢复改 DIBV5 直写（大图不再秒级阻塞）
- **发布工程**：user_version schema 迁移器；四处版本一致性校验（`node scripts/verify-version.mjs`，接线 pre-push 与 CI）；更新检查 24h 间隔重查；依赖 action 全部钉 commit SHA + dependabot 三生态周更

### 质量审计（2026-10-31 整洁/复用/大文件/性能四维，A–G 七批 20 提交）

- **整洁/复用**：vault stub 与死导出焚除、providers/util 收编 now_ms/human_size/wide 三族重复、直达热键槽位表合一（单一事实源）、clipimage/stage 线协议结构体化
- **大文件拆分**：providers/mod.rs 1116→60（matching/engine/settings_owner 三件）、clipboard.rs 1090→413（db/winclip/watcher/clipboard 四层归位）、stagedrop COM 拆 droptarget、apps 拆 icons/lnk、commands 874→828（blocking! 宏收编 29 处样板）
- **前端拆分**：SettingsView 1658→280（备份域内聚 + 热键录制 hook 化 + 九分区组件化）、App.tsx 1386→1073（PanelFooter/ResultsContextMenu/useMergeMode/ResultsList 四件）
- **性能**：vault 搜索打分形态缓存（写后失效，契约测试锁定）+ 五处每击键热查询 prepare_cached

### 修复

- 设置页脏态保护假阳性：未改任何项 Esc 也弹「放弃更改」（基线与对比的序列化键名漂移致恒脏）；保存成功后不置灰；「返回」按钮绕过未保存确认
- 发布工程：pnpm/action-setup 钉版引用了不可解析的 SHA，致 CI/Release 全部 run「Set up job」秒败（本版发布过程中发现并修复）

## [0.13.0] — 2026-10-28

- 拖拽落区即开中转站面板（设置可关）；落区条停靠角四角可选；细条高度预算 36→44 去扁平
- 落区条竞态修复（DragEnter 与轮询跨线程）；视图展开期间条子抑制
- 图标高并发提取间歇失败修复（全局串行锁 + 失败不缓存，可执行类按路径缓存）
- 图片预览操作条鼠标跟随高亮；drop→开面板移交提前消灭共存窗

## [0.12.0] — 2026-10-28

- 应用配置导出/导入（ConfigFile JSON，账号库走 .zapvault 口令备份）
- 中转站体验批：跨通道刷新/视图内拖入反馈/双击防抖/固定临时分隔线/失败反馈等
- 剪贴板多条合并粘贴（点选保序，Ctrl+Enter 执行）及三轮实测 bug 修复（行号寻址契约、键盘面窗口捕获、执行后不退模式）

## [0.11.0] — 2026-10-27

- 中转站 V1：全局拖拽落区条（QQ 式）、搜索结果右键放入、固定/临时两层、撤销
- 全面审查修复 14 项；中转站评审修复 8 项；插件兜底入口清单与入口词冲突检测
- 样式文件化重构（index.css+App.css → src/styles/ 分类 16 文件，零行为变更）
