# 数据层治理：图片外置 + 库体积/写冲突治理（#26-A）

> 对应 issue #26 的 A 部分（数据层）。父 issue #20；端口工作台分页是 B 部分，
> 另开 PR。
>
> 现场证据（本机，2026-12）：`zap.db` 172.5MB；`clipboard_images` 180 张、
> 图片合计约 1.8 亿字节、单张最大 16.3MB；日志 4 次 `database is locked`；
> WAL 只在退出 checkpoint，删除不回收。

## 1. 目标与不变量

- 图片字节不再随库体积线性增长：库只留 hash / size / 缩略图 / 相对路径。
- 迁移无损、可回退：任何一步失败都不能让用户丢图或看不了图。
- 正常负载 0 次 `database is locked`；WAL 不失控；库体积有上限。
- 搜索/点击时延不退化：数据层治理不得把 IO 压到共享连接锁里（#25 纪律）。

## 2. 图片外置：内容寻址文件仓库

新增 `providers/clipstore.rs`：

| 维度 | 口径 |
|---|---|
| 位置 | `<app_data>/images/<前 2 位 sha256>/<sha256>.png` |
| 命名 | 文件名 = sha256(PNG 字节)，同图重复复制不重复占空间 |
| 写入 | 先写 `.tmp` 再改名——半截文件绝不会被当成有效图片读出 |
| 路径安全 | 相对路径白名单 `<2 位十六进制>/<64 位十六进制>.png`；`../`、绝对路径、盘符一律拒绝（路径来自库，不可全信） |
| 删除 | 删条目**不**即时删文件，由后台 GC 按「库引用集合」延迟回收 |

schema v3：`clipboard_images` 增列 `path TEXT NOT NULL DEFAULT ''`。
`path` 为空 = 字节仍在 `data` 列；非空 = 字节在文件仓库。两种形态读路径都认，
半新半旧的库不会读不到图。

写路径（`clipimage::store`）：

- 默认 `file` 模式：PNG 写文件，库里 `data` 列留空（只留缩略图）。
- 文件写失败（磁盘满/权限）→ 回退内嵌，功能不中断，只是库会长。
- `inline` 模式（设置项「图片存储 → 存库内」）：全部留库内，等价旧行为。

读路径（`clipimage::row` + `load_payload`）：

- 锁内只取行（纯 DB 点查），**读文件在锁外**——16MB 的文件 IO 压在共享连接
  锁上会让搜索与账号库动作排队（#25 锁纪律）。
- 文件缺失/读失败 → 回退内嵌 BLOB；两处都没有才算图片不可得。

## 3. 迁移与回退

后台维护线程 `providers/maintenance.rs`（`zap-db-maint`，启动后 20s 首轮）：

1. **迁移**（`clipimage::migrate_to_files`）：逐行
   校验 `sha256(data) == 行内 sha256` → 写文件 → 回读文件校验哈希 → 置 `path`。
   哈希不自洽的行跳过（不把损坏传播到文件系统）。全部行置完后再统一清
   `data` 列——清空前每行都有两份可读，随时可回退。
   - **先备份库**（规格要求）：清 BLOB 是本流程唯一不可逆的一步，迁移前先
     checkpoint 再把库文件复制成 `zap.db.bak-migrate-<ts>`，只留最新一份
   - **逐行取字节**：不一次性把 180MB 的 BLOB 读进内存（同一时刻只有一张图）
   - **每轮都跑**（幂等，无事可做时只是一条 count 查询）：用户从「存库内」
     切回「外置」后，存量行也要被搬出去，不能只靠进程启动那一次
2. **回退**（设置项切到「存库内」）：`clipimage::rehydrate_inline` 把外置文件
   搬回 BLOB 列，zap 完全不依赖图片目录。
3. **GC**（`clipstore::sweep`）：扫描文件目录，删掉「库引用集合」之外、
   且 mtime 超过 10 分钟宽限期的文件。宽限期挡住「入库线程刚写完文件、
   路径列还没提交」的竞态；延迟删除避开「回贴正在读」与「新行复用同 sha」。

## 4. 库治理

| 动作 | 之前 | 之后 |
|---|---|---|
| `quick_check` | 每次开连接全库扫（进程内 3 次） | 进程内只查一次；跨进程靠「上次是否干净退出」+ 24h TTL，崩溃/断电后必查 |
| 写冲突 | `busy_timeout=1500`，冲突即丢条目 | 后台写连接 `busy_timeout=5000` + 退避重试（20/60/150ms）；UI 共享连接仍 1.5s 快速失败 |
| 冲突计数 | 无 | `database is locked` 计数进诊断（`db_maint` 行的 `lock_err`） |
| WAL | 只在退出 checkpoint | 每 5 分钟 checkpoint，WAL > 8MB 时 TRUNCATE |
| 空间回收 | 删除不回收 | 新库开 `auto_vacuum=INCREMENTAL`；存量库整库 VACUUM 转换（**空闲才做 + 失败退避 30 分钟**），之后增量回收 |

整库 VACUUM 会独占写锁，两道闸门挡住它撞上用户：最近 60 秒有写库就跳过
（写库时刻由 `write_retry` 记录），失败后至少隔 30 分钟再试。

坏库自愈不变：开不了或 `quick_check` 非 ok → 三件套隔离改名
（`zap.db.broken-<ts>`）→ 重建空库继续。

## 5. 大图内存峰值

| 位置 | 之前 | 之后 |
|---|---|---|
| 超级面板热键路径抓原图 | `arboard::get_image` 解码成 RGBA：DIB 副本 + RGBA 缓冲并存，4K ≈ 66MB | 原样抓 DIB 字节（不解码），写回时逐字节还原；非常规格式才回退 RGBA 路径 |
| 图片入库队列 | 深度 4（4K RGBA ≈ 130MB 常驻） | 深度 2（≈66MB）+ 入队前像素上限 1600 万（超限拒收并留痕） |
| 迁移读 BLOB | 一次性 collect 全部内嵌字节（本机 180 张 ≈ 180MB 峰值） | 先取 (id, sha)，再逐行取字节：同一时刻只有一张图在内存 |

## 6. 验收口径

- 现有 180 张图片迁移成功、可预览/回贴；迁移中断可回退（行保持内嵌）。
- 库体积稳定：图片外置后 `db_bytes` 只随文本/索引增长；图片目录可清空。
- 正常负载（连续复制/截图/搜索）0 次 `database is locked`；`lock_err` 不涨。
- 端口工作台（#26-B）：5000 行首屏 < 200ms，可翻页/过滤。

## 7. 诊断

见 `docs/diagnostics.md` §2.5：`db_maint` 系列行（体积、迁移、GC、回退、
写冲突计数）。

## 8. 相关文件

- 新增：`src-tauri/src/providers/clipstore.rs`、`src-tauri/src/providers/maintenance.rs`
- 改：`providers/clipimage.rs`（外置读写/迁移/回退）、`providers/db.rs`
  （schema v3、quick_check 降频、写重试、auto_vacuum）、`providers/engine/facade.rs`
  （读文件移出锁）、`providers/watcher.rs`（写连接口径、队列上限）、
  `providers/winclip.rs` + `providers/superpanel.rs`（原样抓图）、`providers/settings.rs`
  与前端设置页（图片存储模式）
