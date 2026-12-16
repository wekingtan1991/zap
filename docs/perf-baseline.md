# 搜索性能基线（#21）

> 目的：为 #22–#24 的优化提供可复现的对照基线，并记录 #21 埋点自身的开销。
> 结论先行：**埋点热路径开销约 11.5µs/次，占本次 P95（11.58ms）的 0.10%，低于 1% 验收线**；
> 默认 1/10 采样时摊薄到约 0.01%。基线里已抓到一次 `files` 源 785ms 的离群。

## 1. 口径

- 机器：wekingtan / 12th Gen Intel Core i7-1260P（与 `docs/benchmarks/baseline.json` 同机）
- 日期：2026-12-16
- 代码：master `99e0f16` + #21 埋点（仅新增诊断，无搜索行为改动）
- 构建：`pnpm build:smoke`（release，smoke identifier 隔离数据目录）
- 端到端口径：`pnpm bench:e2e`，键入节奏 15ms/字符，主指标 = 末键 → 结果 DOM commit，**不含 80ms 防抖**
- 后端口径：`perf search` 行的 `total_ms`（`search` 命令入口到返回），同一台机器、预热后连续采样

## 2. 埋点前的三轮 e2e（master 未改动）

| 轮次 | set | json | note | M1 CDP 就绪 | M1 首帧 |
|---|---|---|---|---|---|
| 1 | 31ms | 23ms | 807ms | 1326ms | 488ms |
| 2 | 22ms | 9ms | 33ms | 1125ms | 224ms |
| 3 | 10ms | 35ms | 816ms | 1391ms | 616ms |

三轮均报「重载注入未生效 → invoke 分段缺失」，现成 e2e 只能拿到端到端；`note` 的双峰
（33ms / ~810ms）在后端埋点落地后被解释为 `files` 源偶发离群（见 §3）。

## 3. 埋点后的后端分布（198 次真实键入，全量采样）

| 指标 | P50 | P95 | P99 | max |
|---|---|---|---|---|
| `total_ms` | 3.39 | 11.58 | 21.63 | 786.39 |

分源（P50 / P95 / max，ms）：

| 源 | P50 | P95 | max |
|---|---|---|---|
| `probe_ms` | 0.01 | 0.03 | 0.10 |
| `join_ms` | 2.23 | 10.20 | 785.31 |
| `clip_wait_ms` | 0.00 | 0.00 | 0.00 |
| `clip_hold_ms` | 0.47 | 0.86 | 2.83 |
| `apps_ms` | 0.25 | 0.48 | 1.01 |
| `files_ms` | 0.00 | 0.00 | 784.94 |
| `winsys_ms` | 0.03 | 6.29 | 26.23 |
| `clipboard_ms` | 0.24 | 0.57 | 2.37 |
| `recent_ms` | 0.01 | 0.02 | 0.03 |

**唯一一次 >100ms**：`req=29`，`total_ms=786.39`，`slowest=files`（784.94ms）——与 §2 中
`note` 的 ~810ms 双峰吻合。这正是 #21 要回答的问题：慢在 `files` 源，而不是渲染或锁。

## 4. e2e 端到端的双峰是窗口节流，不是埋点

同一批 50 次键入里，e2e 的「末键→渲染」呈两档：4–52ms 与 806–1306ms；对应的后端
`total_ms` 全部在 1.4–28.4ms。**采样关闭（`ZAP_PERF_SAMPLE=0`）后重跑 10 次，双峰依旧**
（827 / 823 / 855ms），说明该平台期与埋点无关，更符合窗口失焦后 Chromium 定时器被
节流到 1Hz 的表现（e2e 脚本头注释也记录了 CDP 长会话不稳定的既有事实）。

因此：**P95 对照以后端 `total_ms` 为准**；e2e 端到端只用于看趋势，不用于 <1% 级判定。

## 5. 埋点开销（验收项：P95 退化 < 1%）

`cargo test --lib perf_落盘开销实测 -- --ignored --nocapture`（n=500）：

| 环节 | 单次耗时 |
|---|---|
| `format_search_perf`（12 源、约 200 字节） | 10.89µs |
| 入队（热路径实际成本） | 0.58µs |
| 直接同步落盘（对照，已不在热路径） | 1099.62µs |

- 热路径 = 格式化 + 入队 ≈ **11.5µs/次**；相对 P95 11.58ms 为 **0.099%**，满足 <1%。
- 默认 1/10 采样时摊薄到 ≈ **0.01%**。
- 直接写盘在 Windows 上单次约 0.3–1.1ms（open/close + 杀软扫描），若留在热路径会直接
  吃掉 3–9% 的 P95——所以 perf 行改为**有界队列 + 专用写线程**，队列满即丢弃，诊断不阻塞搜索。

## 6. 复现

```powershell
pnpm build:smoke
# 全量采样跑 e2e（示例 10 次一组；长会话 CDP 不稳，建议分批）
$env:ZAP_PERF_SAMPLE = "1"
$env:ZAP_BENCH_JSON = "1"
$env:ZAP_BENCH_QUERIES = "set,json,note,code,mail,file,proj,dbg,log,doc"
pnpm bench:e2e
# 关闭采样对照
$env:ZAP_PERF_SAMPLE = "0"
pnpm bench:e2e
```

日志：`%APPDATA%\com.ais.zap.smoke\zap.log`（smoke 隔离目录）。

## 7. 边界

- smoke 实例是隔离数据目录，剪贴板/应用历史远少于真实用户；本基线用于对照埋点开销与
  相对变化，不代表真实用户分布的绝对值。
- 真实机器采样：在正式版上设 `ZAP_PERF_SAMPLE=1`，按 `docs/diagnostics.md` §4 的口径
  连续 ≥50 次键入后统计 `total_ms`。

## 8. #22 分源预算与慢批补发（2026-12-16）

针对 §3 中唯一 `files` 785ms 离群：`search` 从「等齐所有源」改为「快批 + 慢批补发」。

- **分源预算**：`apps` / `clipboard`（needs_conn）仍在快批内联执行；`files` 150ms；
  `winsys` 80ms；其余非 needs_conn 源默认 50ms（`Plugin::budget_ms`，见
  `docs/diagnostics.md` §2.1）。
- **执行模型**：固定 4 个常驻线程 `zap-search-{0..3}` 取代每击键新建线程；同一源上一
  请求未结束时，新击键直接跳过该源（不排队不等待预算），慢源不阻塞后续击键；快批严格
  只收录 `completed_at <= deadline` 的槽位，超时槽位返回空并在后台继续。
- **慢批**：超时源完成后发 `zap://search-partial`（`requestId` + 完整有序快照：probe +
  快批已收录 + 所有已到达慢批，按注册序拼接）；空结果不发事件。无 `requestId` 的
  旧前端走 legacy 路径等齐所有源、不发事件（`SearchItem` 线协议不变）。
- **前端**：按 `requestId` 校验回执/慢批（快批落地前到达的同请求慢批先缓冲再按序合并），
  按快照位次插入新条目并去重，已有条目相对顺序与按 `id` 保持的选中项不变；查询变化/
  隐藏/账号库切换递增代次丢弃旧回执；搜索以面板可见性为门控，隐藏清空 query 后不再
  发 `search`，挂载用 `getCurrentWindow().isVisible()` 兼容 e2e reload。
- **剪贴板打分**：`MatchForms` 按 `(rowid, head)` 缓存（`head` 不可变、命中复用
  `Arc`），300 行 debug 实测冷 `7.30ms` / 热均 `4.22ms`
  （`cargo test --lib 剪贴板300行打分耗时 -- --ignored --nocapture`）；非 ASCII query
  跳过拼音匹配档（ASCII query 的 `suiji` / `weixin` 拼音召回保持不变）。
- **回归锁**：Rust 单测含超时快批降级与后台补发有序快照、乱序慢批快照始终按注册序、
  源占用时下一请求跳过且旧慢批带旧请求号、迟到但先于快批完成走慢批、legacy 不丢超预算
  结果、核心源预算值；前端 `searchStream.test.ts` 锁定位次插入/去重/选中项按 id/乱序
  幂等。验收的完整真机 P95 采样仍按 §6 复现流程在正式版采集（§7 边界同样适用）。
- **最终构建验证（2026-12-16）**：`pnpm build:smoke` 通过；`pnpm bench:e2e` 标准三词
  端到端 `json 27ms` / `note 4ms`（`set` 首问因 CDP 会话开销未捕获末键后 commit，脚本
  既有口径限制）；同轮后端 `perf search` 样本 `total_ms` 0.23–3.35ms，无超预算慢源，
  未见 `search_slow`。`pnpm smoke` 9/9 通过（含 S3 连续 202 键、S4 剪贴板 marker 9 行
  命中）；为适配可见性门控，`ensurePanel` 改用 Tauri `is_visible`（不再用会抢焦点触发
  自动隐藏的 PowerShell 原生探针）。`cargo test --lib` 186 passed（6 ignored）、
  `pnpm test` 83 passed、clippy `-D warnings` 与 `cargo fmt --check` 通过。

## 9. #24 窗口源后台快照与两处 CPU 回归（2026-12-16）

- **窗口源模型**：独立线程 `zap-winsys` 立即产出首份快照，此后每轮刷新结束至少间隔
  1.5s（固定延迟，慢刷新也休眠）；枚举期间不持快照锁，写锁只用于发布换 `Arc`；双重
  预算（整轮 80ms / 单窗口 20ms），超时窗口丢弃并计 `skipped`，整轮耗尽保留旧快照
  （`kept_old=1`）或发布已完成 partial；无响应窗口经 `IsHungAppWindow` 跳过；
  PID→进程名缓存 5s TTL、上限 4096。搜索侧仅短读克隆快照，不 join 后台枚举。详见
  `docs/diagnostics.md` §2.3。
- **修复 #23 回归（appwatch 空转主因）**：`RdcwWatcher::wait` 曾把
  `ReadDirectoryChangesW` 异步调用返回非零误判为「同步完成→目录有变化」。MSDN 语义为
  异步调用返回非零仅表示请求已成功排队；实测临时空目录静置 2s 产生约 23 万次伪
  Changed（USER_START 26 万、PROGRAMDATA 35 万），导致监听线程占满 CPU、无休止对账并与
  内核通知缓冲耗尽（`0x800705AA`）相互放大，拖垮整机与 smoke 会话。修复为 `Ok(())`
  与 `ERROR_IO_PENDING` 统一等待完成事件并取 `GetOverlappedResult`，仅真实完成才报变化；
  新增「静置目录不产生伪事件」回归单测。
- **修复 #24 实现缺陷（慢刷新自旋）**：`snapshot_loop` 原在刷新耗时超过 1.5s 周期时把
  剩余等待算成 0 直接 `continue`，系统被拖慢后 `EnumWindows` 变慢即退化成零休眠忙循环。
  改为每轮刷新后无条件 `recv_timeout(interval)`；新增「慢刷新也休眠不退化成忙循环」回归
  单测。
- **验证**：`cargo test --lib` 207 passed（7 ignored；winsys 8、appwatch 4）、
  `pnpm test` 87 passed、clippy `-D warnings`、`cargo fmt --check`、`check:kb`、
  `check:secrets`、`verify-version` 均通过。`pnpm build:smoke` 后隔离受控启动稳阶段
  实测 `zap.exe` 稳态 CPU 0.74%（单核口径，12s 预热后测 8s）；`pnpm smoke` **10/10
  通过、总耗时 177.3s**（S3b 多窗口后台快照 A=1 行 / B=1 行、S3 202 键、S8 `[E]` 0 条）；
  该轮日志 `perf winsys` 采样 16 行、最大 `total_ms=10.36ms`、`budget_hit=0` /
  `kept_old=0`，`perf apps_reconcile` 0 次、appwatch 警告 0 条。
