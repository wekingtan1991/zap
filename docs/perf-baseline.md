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
