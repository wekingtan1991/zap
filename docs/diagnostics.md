# 诊断与卡死现场采集（#21 / #22 / #23 / #24 / #25 / #26）

> 适用版本：v0.20.2 之后。目标：一次真实搜索能在 `zap.log` 里定位最慢源与锁等待；
> 卡死时能按本文抓 dump 并知道先看哪些线程。日志不含 query 原文、剪贴板内容、
> 密码与路径——只记长度、耗时与源 id。
>
> #22 起搜索走「快批 + 慢批补发」（见 §2.1）：`perf search` 仍记录首屏快批的
> 请求耗时，超时源的补发另有 `perf search_slow` 行；两者都不含查询原文。
> #24 起窗口源改为后台快照线程（见 §2.3）：`perf winsys` 记录每一轮后台刷新及
> 发布/回退情况，搜索热路径不再触发枚举。
> #25 起共享连接锁有纪律行（见 §2.4）：等锁或持锁超阈值落 `[W] clip_lock`，
> 命令层（点击条目、账号库动作）从此也有现场可查。
> #26 起数据层有维护行（见 §2.5）：库/WAL/图片体积、迁移与回收进度、写冲突计数。

## 1. 日志在哪

- 位置：应用数据目录下 `zap.log`（设置 → 关于页有入口）；超 1MB 轮转为 `zap.log.old`，只留一代。
- 每行格式：`<Unix 毫秒>\t<内容>`；perf 行以 `perf\t` 开头，字段用 Tab 分隔、值内无空格，可直接 grep。
- 现有 `shown\temit`、`index\t首扫耗时` 等行保持不变。
- perf 行走有界队列 + 后台线程落盘（不阻塞搜索）；队列满时直接丢弃该行，进程被强杀/崩溃时
  队列里最后不到 1 秒的 perf 行也可能丢失——卡死（进程仍在）不受影响，写线程照常排空。

## 2. perf 行字段

### `perf search`（每次键入搜索，采样命中时一行）

| 字段 | 含义 |
|---|---|
| `req` | 进程内自增请求号，便于同一行内对照 |
| `qlen` | query 字符数（码点），**不记原文** |
| `total_ms` | `search` 命令入口到返回的总耗时（流式时为首屏快批） |
| `probe_ms` | 万能输入框识别（`probe_all`）耗时 |
| `join_ms` | 等待并行源完成或各自预算到期的耗时 |
| `clip_wait_ms` | needs_conn 源等共享连接锁的总等待（apps + clipboard） |
| `clip_hold_ms` | needs_conn 源持锁执行的总耗时（真正拖住 vault/设置的部分） |
| `src_n` | 本次参与并已调度（Skipped 不计）的源数量 |
| `slowest` / `slowest_ms` | 最慢源 id 与其耗时 |
| `apps_ms` / `files_ms` / `winsys_ms` / `clipboard_ms` / `recent_ms` | 核心源固定字段；未参与时记 `0.00`，保证每行都可 grep |
| `src` | 全部已调度源明细：`id:ms` 逗号分隔，按注册序；超预算槽位记预算值（`files:150.00`），实际耗时看 `search_slow` |

### `perf search_slow`（慢源后台补发，每源一次）

超时/迟到源在后台完成后经 `zap://search-partial` 补发时落一行（空结果不发事件也不落行）。

| 字段 | 含义 |
|---|---|
| `req` | 前端请求号（`requestId`），与 `zap://search-partial` 负载一致；**不同于** `perf search` 行的 `req` 采样序号 |
| `source` | 补发源 id（如 `files`） |
| `items` | 该源补发的条目数 |
| `late_ms` | 完成时刻超出该源预算的毫秒数 |
| 行首耗时 | 该源实际执行耗时（`run_ms`） |

### 2.1 流式搜索（#22）语义与事件

- 分源预算：`apps` / `clipboard`（needs_conn）在快批内联执行不设预算；`files` 150ms；
  `winsys` 80ms；其余非 needs_conn 源默认 50ms（`Plugin::budget_ms`）。
- 快批：`search` 命令返回 `requestId` 对应查询的已按时完成条目（probe 置顶 + 按注册序）。
  预算内的源若已完成则收录；超预算槽位返回空，源在固定 4 线程池后台继续。
- 慢批事件 `zap://search-partial`：负载 `{ requestId, source, items }`，`items` 是
  「probe + 快批已收录 + 所有已到达慢源」按注册序合并后的完整有序快照。同一查询可能
  收到多条（不同源先后完成），前端按 `requestId` 过滤、按 id 去重并按快照位次插入，
  已渲染条目相对顺序与选中项（按 id）不变；补发源结果为空时不发事件。
- 取消/代次：前端查询变化、面板隐藏（`zap://hidden`）或进入账号库时递增代次并清空
  缓冲，旧回执与旧 `requestId` 慢批一律丢弃；可见性门控确保隐藏期间（含清空 query 后）
  不再发起 `search`。面板隐藏/重新呼出通过 `getCurrentWindow().isVisible()` 兼容重载。
- 同源占用：上一请求的慢源仍在后台时，新击键直接跳过该源（不排队不等待预算），
  旧结果即使到达也因旧 `requestId` 被丢弃；慢源不阻塞后续击键。
- 兼容：`search` 命令 `requestId` 为可选参数；旧前端不传时后端走 legacy 单次路径
  （等齐全部已调度源、不发慢批事件），旧前端可忽略未知事件 `zap://search-partial`。
  `SearchItem` 线协议字段未变。
- 日志隐私：快慢批事件与所有 perf 行只含 requestId、源 id、条目数、耗时；不记录
  query 原文、剪贴板内容、密码或路径。

### 其他阶段行

| 行 | 字段 | 说明 |
|---|---|---|
| `perf open` | `total_ms` `clip_wait_ms` `clip_hold_ms` `items` | 空 query 呼出组装（含最近剪贴板识别） |
| `perf apps_scan` | `total_ms` `walk_ms` `com_ms` `entries` | 应用索引全量扫描（首扫 / 5 分钟兜底）；`com_ms` = UWP AppsFolder 的 COM 枚举 |
| `perf apps_refresh` | `total_ms` `entries` `changed` | 索引全量刷新总耗时（扫描 + 按需重建 + 缓存清理 + 热替换）；`changed=0` 表示素材未变、未重建未清理 |
| `perf apps_reconcile` | `total_ms` `entries` `added` `removed` `changed` | 开始菜单增量对账（监听事件去抖后或 10s 兜底）；素材无变化时各项计数为 0 |
| `perf icon_backfill` | `total_ms` `pending` `filled` `skipped` | 后台图标补齐（COM/Shell 提取）；`pending` = 待补键数，`skipped` = 命中负缓存/退避跳过数 |
| `perf winsys` | `total_ms` `windows` `fresh` `skipped` `budget_hit` `kept_old` `swap_ms` `read_wait_us` | 后台窗口快照刷新（`zap-winsys` 每轮刷新后间隔 1.5s）：`windows` = 当前发布快照条目数（`kept_old=1` 时为旧快照长度），`fresh` = 本轮成功探查窗口数，`skipped` = 无响应/窗口级超时跳过数（常规过滤不可见/工具窗/空标题不计），`budget_hit` = 80ms 整轮预算提前结束，`kept_old` = 预算耗尽保留旧快照，`swap_ms` = 发布换 Arc 耗时，`read_wait_us` = 自上次发布以来搜索侧读快照最大锁等待（微秒） |

### 2.2 应用索引增量（#23）语义与状态

- 呼出面板不再触发应用全量重扫（仅保留最近剪贴板刷新）。应用索引由后台线程
  `zap-app-index` 驱动：启动后先在 `zap-app-watch` 线程注册开始菜单目录监听
  （`ReadDirectoryChangesW`），再做一次首扫（COM 在此线程 `ComScope` 初始化一次，
  退出配对 `CoUninitialize`）；首扫完成前状态为 `warming`，完成后为 `ready`。
- 监听变化事件去抖 300ms 后做**增量对账**（只重走开始菜单 `.lnk` 描述并 diff，
  复用未变条目的拼音 forms 与图标键，只对新增/变更条目重建；无变化不发布、不清理）。
  UWP AppsFolder 的 COM 枚举只随全量刷新（5 分钟兜底 / 首扫）执行。
- 监听不健康（目录暂时不可用/打开失败）时自动重连，并退化为 10 秒低频增量对账；
  监听失败日志只含重试间隔与错误，不记路径。
- 图标回填由 `zap-app-icons` 单飞线程执行，成功写 `<key>.png`；失败写
  `<key>.fail`（`attempts next_retry_unix_ms`）负缓存，重试退避 1 小时起指数翻倍、
  封顶 24 小时，跨会话跳过且不改写标记。缓存 prune（清理孤儿 `.png`/`.fail`）只在
  索引实际变化（全量或增量有增删改）时执行。
- 就绪状态通过命令 `app_index_state` 返回 `{ state: "warming" | "ready", entries }`；
  前端空结果且 `warming` 时显示「索引中」并轮询，转 `ready` 后自动重搜一次。
- 索引发布走 `Arc` 快照短写锁切换，搜索只短读克隆快照；增量重建/图标提取/磁盘
  清理均不持写锁，刷新期间搜索不出现写锁等待。

### 2.3 窗口源后台快照（#24）语义

- 独立后台线程 `zap-winsys` 随启动立即产出首份快照，之后每轮刷新结束都至少间隔
  1.5s 再刷下一轮（固定延迟：刷新耗时超过 1.5s 时仍休眠一整轮，慢枚举不会退化成
  零间隔忙循环）；`SearchEngine` 启动时 `winsys::warm()` 幂等拉起。搜索侧只短读
  克隆 `Arc` 快照，**不 join 未完成的枚举**；首份快照未就绪直接返回空（不同步枚举）。
- 枚举期间不持任何快照锁：`EnumWindows` 只收集顶层句柄，逐窗口探查在锁外完成；
  写锁只在发布换指针的微秒级窗口持有，`read_wait_us` 观测搜索侧读锁等待。
- 双重预算：整轮 80ms、单窗口 20ms（传 `min(单窗口预算, 剩余整轮预算)`）。探查耗时
  超出窗口预算即丢弃该窗口结果并计入 `skipped`，不重试；整轮预算耗尽且还有未处理
  句柄时置 `budget_hit=1`。此时已有旧快照 → 保留旧快照（`kept_old=1`，搜索返回
  stale）；尚无旧快照 → 发布已完成的 partial（一个也没探到则不发布，下轮重试）。
- 无响应窗口经 `IsHungAppWindow` 跳过并计 `skipped`。跨进程顶层窗口标题读取仍用
  `GetWindowTextW`：MSDN 保证目标有 caption 时由内核缓存返回、不向目标线程发消息；
  本机实测目标 WndProc 阻塞 8s 时跨进程 `GetWindowTextW` 仍 1–5ms 返回，而
  `SendMessageTimeoutW(WM_GETTEXT, SMTO_ABORTIFHUNG, 50ms)` 等满超时（约 60ms，
  `ERROR_TIMEOUT`）且对提权窗口受 UIPI 影响——故未采用。`GetWindowTextLengthW`
  预调用一并去掉（单次有界读取，缓冲 512 截断）。
- PID→进程名缓存加 5s TTL：过期后重新 `OpenProcess + QueryFullProcessImageNameW`
  解析，PID 复用不会长期显示错进程名；慢路径不持缓存锁，缓存超 4096 条整体清空。
- 窗口匹配/排序（`score * 0.55 - 名次`、拼音 forms、id `win:{:x}`、target 十进制
  hwnd、subtitle 进程名）与激活/粘贴逻辑保持不变。

### 2.4 共享连接锁纪律（#25）

共享连接（剪贴板历史 / 账号库 / 设置共用一把 SQLite 连接）此前只在搜索与空面板
呼出路径记等待时长，命令层（点击条目、账号库动作）没有现场可查。现在所有经
`SearchEngine::conn()` 取锁的路径都在锁释放时判定一次：

| 行 | 字段 | 说明 |
|---|---|---|
| `[W] clip_lock` | `wait_ms` `hold_ms` | 等锁或持锁超阈值时落一行；这是告警行不是 perf 行，不受采样率影响 |

- 阈值：等锁 ≥ 50ms 或持锁 ≥ 200ms 才落行，低于阈值不记，避免长会话被锁抖动刷屏。
- `wait_ms` 大：有别的线程占着共享连接（搜索源、账号库动作、导入导出），本次调用在排队；
  「点了没反应」多半出在这里。
- `hold_ms` 大：占锁者自己在锁内做了慢操作。账号库复制已改两段式（锁内只取密文，
  解密与剪贴板复制在锁外），复制类动作的 `hold_ms` 应回到毫秒级；若又出现数百毫秒，
  说明有人把慢操作放回了锁内。

### 2.5 数据层维护（#26-A）语义与事件

图片全图字节外置到内容寻址文件仓库（`<app_data>/images/<aa>/<sha256>.png`），
库里只留 hash / size / 缩略图 / 相对路径；库不再随截图无限增长。后台维护线程
（`zap-db-maint`，启动后 20s 首轮，之后每 5 分钟一轮）落下列行。

| 行 | 字段 | 说明 |
|---|---|---|
| `db_maint` | `db_bytes` `wal_bytes` `img_bytes` `img_rows` `page_count` `freelist` `lock_err` `cycle_ms` | 每轮一行：库文件/WAL/图片目录体积、图片行数、页数与空闲页、写冲突累计次数、本轮耗时 |
| `db_maint img_migrate` | `pending` `migrated` `skipped` `cleared` `elapsed_ms` | 图片外置迁移：待迁行数、成功行数、跳过行数（哈希不自洽或写盘失败）、已清空的 BLOB 行数、耗时 |
| `db_maint 迁移前备份库` | `bytes` | 清 BLOB 前对库文件的备份（只留最新一份 `zap.db.bak-migrate-<ts>`） |
| `db_maint img_gc` | `removed` | 孤儿图片文件回收：删掉多少个 DB 里已无引用的文件 |
| `db_maint img_rehydrate` | `pending` `done` `failed` | 回退到「存库内」模式：把外置文件搬回 BLOB 列的结果 |
| `db_maint auto_vacuum 转换完成/失败` | `elapsed_ms` | 存量库转成增量回收模式的结果（要重写整库，失败不影响使用） |
| `db_maint 整库回收跳过` | — | 最近 60 秒有写库，本轮不做整库 VACUUM（避免独占写锁撞上用户录入） |
| `[W] db_maint wal_checkpoint 失败` | — | WAL checkpoint 失败（WAL 继续涨，看 `db_maint` 的 `wal_bytes`） |

- **写冲突计数**：`lock_err` 统计所有 `SQLITE_BUSY/LOCKED`。监听与图片 worker
  的写路径带退避重试（20/60/150ms），UI 侧共享连接仍是 1.5s 快速失败
  （#25 锁纪律）。计数持续增长说明写竞争变严重，看 `db_maint` 的 `wal_bytes`
  与 `cycle_ms` 判断是不是 checkpoint 没跑成。
- **quick_check 降频**：全库结构校验只在「上次进程不是干净退出」或「距上次
  校验超过 24h」时做；进程内三个连接只查一次。崩溃/断电后必查——那正是坏库
  最容易出现的时候。坏库仍走隔离重建（`zap.db.broken-<ts>`），现场保留。
- **图片迁移可无损**：逐行写文件后回读校验 sha256，一致才置路径并清 BLOB；
  校验不过的行保持内嵌（功能不受影响）。设置项「图片存储 → 存库内」是回退
  通道：后台线程把外置文件搬回库里，zap 不再依赖图片目录。

## 3. 采样开关

默认 1/10 采样，避免每击键写盘；超过阈值（默认 100ms）的慢请求另有一条保底，
但节流到 1 秒最多一行——`files` 的 250ms 超时不会把日志刷爆。

| 环境变量 | 默认 | 含义 |
|---|---|---|
| `ZAP_PERF_SAMPLE` | `10` | `1` = 全量（测 P95 用）；`0` = 关闭采样（只留慢请求保底）；`N` = 1/N |
| `ZAP_PERF_SLOW_MS` | `100` | 慢请求阈值（毫秒） |

示例（PowerShell，临时全量采样后启动）：

```powershell
$env:ZAP_PERF_SAMPLE = "1"; $env:ZAP_PERF_SLOW_MS = "100"; .\zap.exe
```

开关只影响日志，不改变搜索行为、排序与超时。

## 4. 怎么读

- 找最慢源：`Select-String -Path zap.log -Pattern "perf.search" | Select-Object -Last 50`，看每行 `slowest` 与 `src`。
- 慢源补发：`Select-String -Path zap.log -Pattern "perf.search_slow"` 看 `source`、`late_ms` 与实际执行耗时；快批 `src` 中超预算源记的是预算值。
- 锁排队：比较 `clip_wait_ms`（排队）与 `clip_hold_ms`（持锁执行）。等待高说明其他命令在抢连接；持有高说明 DB 源本身慢。
- 共享连接锁告警：`Select-String -Path zap.log -Pattern "clip_lock"`；`wait_ms` 大说明有人占着连接（本次调用在排队），`hold_ms` 大说明占锁者把慢操作放进了锁内。
- 长会话卡死前最后一条 `perf` 行的 `req`/`total_ms`，配合下方 dump 的线程栈时间段对照。搜索池线程名为 `zap-search-{0..3}`；应用索引相关线程为 `zap-app-index`（协调/全量扫描与首扫）、`zap-app-watch`（开始菜单目录监听，每个根目录一个）、`zap-app-icons`（图标回填）；窗口快照线程为 `zap-winsys`（周期枚举，不阻塞搜索）。
- 窗口源刷新：`Select-String -Path zap.log -Pattern "perf.winsys"`；`budget_hit=1` 且 `kept_old=1` 表示本轮超预算并回退旧快照，结合 `skipped`（无响应/超时窗口数）与 `total_ms` 判断是否长时间卡在个别窗口；`read_wait_us` 长期接近 0 说明搜索侧读快照无锁竞争。
- 应用索引增量：`Select-String -Path zap.log -Pattern "perf.apps_(scan|refresh|reconcile)|perf.icon_backfill"`；无变化呼出/对账应只有 `apps_reconcile` 且计数全 0，`apps_scan` 应只在启动与 5 分钟兜底出现。
- P50/P95/P99 口径：同一台机器、预热后、连续 ≥50 次键入；从 `invoke("search")` 发出到结果 DOM commit，**不含 80ms 防抖**；按 `total_ms`（后端快批）与前端 `[zap] search perf`（dev）分别统计。慢批补发不重新计时首屏，单独看 `search_slow`。

前端计时为 dev-only 控制台行（`[zap] search perf qlen=.. invoke=..ms commit=..ms total=..ms`），
与后端 `perf search` 行按时间对齐；生产不上送、不新增 IPC。

## 5. 卡死现场采集（Windows）

### 5.1 先抓 dump，再结束进程

1. 卡死时不要先杀进程（杀掉就没了现场）。
2. 任务管理器 → **详细信息** → 找到 `zap.exe` → 右键 → **创建转储文件**。
   默认落在 `%LOCALAPPDATA%\Temp\zap.exe.DMP`（任务管理器会弹窗给出完整路径）。
3. 记录卡死发生的本地时间，与 `zap.log` 最后几行的时间戳对照。
4. 需要可重复采集时用 Sysinternals：`procdump -ma -n 1 zap.exe zap.dmp`。

### 5.2 看哪些线程

用 WinDbg 打开 dump（`File → Open dump`），先跑：

```
~*k      # 所有线程栈
!analyze -v
```

排查顺序：

1. **主线程（UI）**：栈里出现 `sqlite3_step`、`SHCreateItemFromParsingName`、`IEnumShellItems::Next`、`WaitForSingleObject` 中任意一个，说明主线程被同步 IO/COM 占住——这是长会话卡死最常见形态。
2. **等锁线程**：栈落在 `std::sync::Mutex` / `parking_lot` / `WaitForSingleObject`，说明在等 `clip` 连接锁；对照 `clip_hold_ms` 判断谁持锁。窗口快照已改为 `Arc` 短读/短写（#24），不再有跨枚举持有的快照互斥锁。
3. **COM/RPC 线程**：`CoCreateInstance`、`CoInitializeEx`、`RPC` 帧，多为 UWP AppsFolder 枚举或 Shell 图标提取卡住。
4. **Everything/HTTP 线程**：`WinHttp`/socket 帧，多为 `files` 源 250ms 超时或端口探测。
5. **窗口快照线程**：`zap-winsys` 栈里停在 `EnumWindows` / `GetWindowTextW` / `IsHungAppWindow` 只影响快照新鲜度（超时回退旧快照或保留 partial），不会拖住搜索；结合 `perf winsys` 的 `budget_hit` / `skipped` / `kept_old` 判断。

### 5.3 栈关键字速查

| 关键字 | 可能卡点 |
|---|---|
| `GetWindowTextW` / `EnumWindows` / `IsHungAppWindow` | 窗口快照（`winsys` 后台线程 `zap-winsys`，不阻塞搜索） |
| `SHCreateItemFromParsingName` / `IEnumShellItems` | UWP COM 枚举（`apps_scan.com_ms`） |
| `sqlite3_step` | 共享连接上的查询（`clip_hold_ms`） |
| `WaitForSingleObject` / `NtWaitForSingleObject` | 锁等待或同步 IO |
| `SendMessageW` | 跨进程窗口消息阻塞 |

### 5.4 采集清单（反馈问题时附上）

- `zap.log` 与 `zap.log.old`
- dump 文件（压缩后）
- 卡死时间点、当时在做什么（呼出/连续输入/切换窗口）、是否装了 Everything
