//! 搜索引擎（自 providers/mod.rs 拆出，审计 C2）：SearchEngine 装配 + 各域
//! 搜索编排（probe / 并行 / 空面板组装 / 入口词冲突）；各域 facade 见 engine/facade.rs。
//! 兄弟 provider 与 SearchItem 经 use super::* 引入——与拆分前同一可见域

use rusqlite::Connection;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use super::*;

// 各域 facade 的实现体（impl SearchEngine 分文件，零逻辑变化）
mod facade;

/// 搜索池固定线程数（#22）：替代每击键为每个非 needs_conn 源新建线程，
/// 常驻 Worker 取任务执行；4 路足以让 files/winsys 等慢源与快源并行，
/// 又不会因击键连发把线程数放大到"击键数×源数"
const SEARCH_POOL_WORKERS: usize = 4;

/// 慢批事件负载（`zap://search-partial`）：携带触发补发的源 id 与
/// "截至目前按注册序合并后的完整有序快照"。前端按 requestId 丢弃过期事件，
/// 再按快照位次插入新条目——已有条目相对顺序不变、不重复。
/// 只含 SearchItem，不改变其线协议字段
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchPartial {
    pub request_id: u64,
    pub source: String,
    pub items: Vec<SearchItem>,
}

type EmitFn = Arc<dyn Fn(SearchPartial) + Send + Sync>;

/// 工具 Dock 的一条入口：条目本体 + 供细条渲染的短名与入口词。
/// 短名取 PluginMeta.title（如「中转站」，比条目标题「打开中转站」更合细条），
/// 入口词取 PluginMeta.entries 供 chip 悬停提示——两者都随插件声明走，前端不硬编码
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolEntry {
    pub item: SearchItem,
    pub label: String,
    pub words: Vec<String>,
}

pub struct SearchEngine {
    /// 共享连接：剪贴板历史 / vault / appconfig 共用（WAL 下与监听线程的写连接并存）。
    /// 访问一律走 conn() 出口（run_sources 按需传 &Mutex 除外）
    clip: Mutex<Connection>,
    /// 应用源具体句柄：索引状态/图标拉取走具体类型，不经过 trait 对象；
    /// 同一 Arc 也注册在 plugins 里，搜索时与其他源一视同仁
    apps: std::sync::Arc<apps::AppsPlugin>,
    /// 最近文件源具体句柄：呼出时节流重扫要走具体类型（同 apps 的理由）
    recents: std::sync::Arc<recent::RecentsPlugin>,
    /// 搜索捷径源具体句柄：设置页读写清单要走具体类型（同 apps 的理由）
    shortcuts: std::sync::Arc<shortcuts::ShortcutsPlugin>,
    /// 插件注册表：搜索贡献 + 剪贴板识别；顺序即结果顺序，勿随意调整
    plugins: Vec<std::sync::Arc<dyn plugin::Plugin>>,
    /// 固定搜索线程池：非 needs_conn 源统一投递，避免每击键创建线程
    pool: SearchPool,
    /// 按插件槽位对齐的 in-flight 占用标记：上一请求的慢源仍在后台时，
    /// 新请求直接跳过该源（快批立即返回），旧慢批携旧 requestId 到达后被前端丢弃
    in_flight: Vec<Arc<AtomicBool>>,
    /// 剪贴板图片外置仓库（#26-A）：全图字节在文件里，库里只留路径。
    /// 读图片时先取行（锁内纯 DB）再读文件（锁外），磁盘 IO 不占共享锁
    images: clipstore::ImageStore,
}

/// 等共享连接锁的告警阈值（ms，#25）：超过即说明连接被长事务占住，
/// 期间的搜索与点击全部排队。取 50ms——点查本身是毫秒级 PK 探查，
/// 正常路径远低于此值
const LOCK_WAIT_WARN_MS: f64 = 50.0;
/// 持有共享连接的告警阈值（ms，#25）：超过即说明有人在锁内做了不该做的事
/// （剪贴板重试、DPAPI、文件 IO、备份写批）。账号库复制已改两段式，
/// 此阈值是那条纪律的守门人——再有人把慢操作塞回锁内，这里会响
const LOCK_HOLD_WARN_MS: f64 = 200.0;

/// 共享连接的锁守卫（#25）：等锁时长在构造时记，持有时长在析构时记。
/// Deref 到 Connection——全部既有调用点（`&conn` 传参、method 调用、
/// `drop(conn)`）无需改动，锁纪律只在这一处收口
pub(crate) struct ClipGuard<'a> {
    guard: std::sync::MutexGuard<'a, Connection>,
    waited_ms: f64,
    acquired_at: Instant,
}

impl<'a> ClipGuard<'a> {
    fn new(guard: std::sync::MutexGuard<'a, Connection>, waited_ms: f64) -> Self {
        Self {
            guard,
            waited_ms,
            acquired_at: Instant::now(),
        }
    }

    /// 本次等锁耗时（ms）：调用方可与自身耗时一起记 perf 行
    pub(crate) fn waited_ms(&self) -> f64 {
        self.waited_ms
    }
}

impl std::ops::Deref for ClipGuard<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.guard
    }
}

impl Drop for ClipGuard<'_> {
    fn drop(&mut self) {
        let hold_ms = ms(self.acquired_at.elapsed());
        if lock_warn(self.waited_ms, hold_ms) {
            diag::log_warn(&format!(
                "clip_lock\twait_ms={:.2}\thold_ms={:.2}",
                self.waited_ms, hold_ms
            ));
        }
    }
}

/// 锁告警判据（纯函数，便于单测锁定阈值语义）
fn lock_warn(wait_ms: f64, hold_ms: f64) -> bool {
    wait_ms >= LOCK_WAIT_WARN_MS || hold_ms >= LOCK_HOLD_WARN_MS
}

impl SearchEngine {
    pub fn new(db_path: &Path) -> Self {
        // 坏库软着陆（open_db_resilient 隔离重建）；走到 panic 只剩磁盘/权限级
        // 故障，panic hook（run 最前）会落盘死因——比静默残废可诊断。
        // 五张业务表 init 收拢在 db::open_db（审计 D1），装配期不再逐个调
        let conn = super::db::open_db_resilient(db_path)
            .unwrap_or_else(|e| panic!("数据库打开与隔离重建均失败: {e}"));
        // 图标缓存随库存放，键 = lnk 路径+mtime 哈希。
        // 索引后台化（评审 P2-02/D2）：empty 空表起步 + 后台线程首扫热替换
        // （refresh 已有 Arc swap 与 refreshing 门）——setup 不再被目录树+UWP
        // COM+图标缓存读阻塞，冷启动热键/托盘就绪优先。首扫耗时落 diag
        // （P2-01 基线纪律），图标 backfill 挂扫描完成回调（冷启动首扫只查
        // 缓存不现场提取的原语义经 refresh 空表路径保持不变）
        let icon_cache = db_path.parent().map(|p| p.join("icons"));
        let index = std::sync::Arc::new(apps::AppIndex::empty(icon_cache.as_deref()));
        index.warm();
        // 窗口快照后台化（#24）：独立线程周期刷新，搜索只读 Arc 快照，
        // 不再同步枚举/不持全局锁；首份快照未就绪返回空
        winsys::warm();
        let apps = std::sync::Arc::new(apps::AppsPlugin { index });
        let shortcuts = std::sync::Arc::new(shortcuts::ShortcutsPlugin::new(&conn));
        let recents = std::sync::Arc::new(recent::RecentsPlugin::new());
        // 注册顺序 = 结果展示顺序（JSON 工具识别 / apps / files / winsys /
        // 剪贴板 / 最近 / 设置 / 搜索捷径 / 网页兜底）。JSON 工具只贡献识别条目、
        // 不参与常规搜索，放最前是识别条目之间的展示顺序；其余与插件化前的拼接
        // 顺序一致，保持前端展示不变；捷径排在兜底源之前（命中时优先于通用搜索）
        let plugins: Vec<std::sync::Arc<dyn plugin::Plugin>> = vec![
            std::sync::Arc::new(jsontools::JsonToolsPlugin),
            std::sync::Arc::new(texttools::TextToolsPlugin),
            // 端口查询：probe 只做字符串判定，取表只在进入工作台后发生
            std::sync::Arc::new(ports::PortsPlugin),
            std::sync::Arc::new(stage::StagePlugin),
            apps.clone(),
            std::sync::Arc::new(files::FilesPlugin),
            std::sync::Arc::new(winsys::WinsysPlugin),
            std::sync::Arc::new(clipboard::ClipboardPlugin),
            recents.clone(),
            std::sync::Arc::new(settings::SettingsPlugin),
            shortcuts.clone(),
            std::sync::Arc::new(web::WebPlugin),
        ];
        // 插件开关从存档加载到静态原子量（热路径只读原子量，不查库）
        for p in &plugins {
            if let Some(meta) = p.meta() {
                let on = appconfig::get(&conn, meta.key)
                    .map(|v| v != "0")
                    .unwrap_or(meta.default_on);
                meta.state.store(on, std::sync::atomic::Ordering::Relaxed);
            }
        }
        // 入口词声明一致性（仅开发期断言）：同一词被多个插件声明会静默双出条目。
        // 与捷径关键词的重合不在此查——那是用户数据，随 plugin_states 现算
        #[cfg(debug_assertions)]
        {
            let no_shortcuts: std::collections::HashSet<String> = Default::default();
            let conflicts = entry_conflicts(
                plugins
                    .iter()
                    .filter_map(|p| p.meta().map(|m| (m.id, m.entries))),
                &no_shortcuts,
            );
            debug_assert!(
                conflicts.is_empty(),
                "插件入口词冲突（同一词被多个插件声明，命中会双出条目）：{conflicts:?}"
            );
        }
        let pool = SearchPool::new(SEARCH_POOL_WORKERS);
        let in_flight = (0..plugins.len())
            .map(|_| Arc::new(AtomicBool::new(false)))
            .collect();
        Self {
            clip: Mutex::new(conn),
            apps,
            recents,
            shortcuts,
            plugins,
            pool,
            in_flight,
            images: clipstore::ImageStore::from_db_path(db_path)
                .unwrap_or_else(|| clipstore::ImageStore::new(db_path)),
        }
    }

    /// 共享连接锁统一出口：毒化口径（panic="abort" 下 poisoning 不可达，expect
    /// 属防御性写法——评审记录）收敛单处，改口径只动这里
    ///
    /// #25：返回带计时的守卫——等锁时长在拿到锁时记，持有时长在释放时记，
    /// 任一超阈值落一行 `[W] clip_lock` warn。共享连接是搜索/点击/账号库共用的
    /// 单把锁：谁占着它多久，直接决定「点了没反应」还是「立刻响应」。
    /// 此前只有搜索与呼出路径（#21）记了等待时长，命令层没有现场可查。
    pub(crate) fn conn(&self) -> ClipGuard<'_> {
        let at = Instant::now();
        let guard = self.clip.lock().expect("clip db poisoned");
        ClipGuard::new(guard, ms(at.elapsed()))
    }

    /// 兼容旧前端（无 requestId）：收齐所有已调度源后返回，不拆快慢批、不发事件
    pub fn search(&self, query: &str) -> Vec<SearchItem> {
        self.run_search(query, None)
    }

    /// 流式搜索（#22）：按源预算在 join 段超时降级，快批立即返回；
    /// 超时源后台继续，完成后经 emit 补发完整有序快照（`zap://search-partial`）
    pub fn search_streaming<F>(&self, query: &str, request_id: u64, emit: F) -> Vec<SearchItem>
    where
        F: Fn(SearchPartial) + Send + Sync + 'static,
    {
        self.run_search(query, Some((request_id, Arc::new(emit) as EmitFn)))
    }

    fn run_search(&self, query: &str, stream: Option<(u64, EmitFn)>) -> Vec<SearchItem> {
        let started = Instant::now();
        let q = query.trim();
        if q.is_empty() {
            // 呼出路径同样在共享连接锁内组装，锁等待/持有一并计时（#21）
            // 等锁时长取自锁守卫自身（#25 守卫统一计时，不再另起一处 stopwatch）
            let conn = self.conn();
            let clip_wait_ms = conn.waited_ms();
            let hold_at = Instant::now();
            let mut items = assemble_opening(&self.plugins, &conn);
            // 空面板即启动台：最近剪贴板之后附最常用应用（frecency，仅真实
            // 启动过的），呼出 → Enter 即启动，不必先打字
            let launches = apps::load_launch_counts(&conn);
            items.extend(self.apps.index.top_launch_items(&launches, 4));
            let clip_hold_ms = ms(hold_at.elapsed());
            drop(conn);
            diag::log_stage(
                "open",
                ms(started.elapsed()),
                &[
                    ("clip_wait_ms", format!("{clip_wait_ms:.2}")),
                    ("clip_hold_ms", format!("{clip_hold_ms:.2}")),
                    ("items", items.len().to_string()),
                ],
            );
            return items;
        }
        // 万能输入框：对输入框内容先跑一轮即时识别（键入/粘贴即识别），
        // 命中条目置顶于常规结果之前。probe/detect 产出的 json/tool/port/info
        // 是内容动作行，必须留在列表；插件入口只来自 fallback_entry()，经
        // tool_entries 命令供给常驻 Dock，绝不按 kind 从结果里拆分
        let probe_at = Instant::now();
        let probe_items = probe_all(&self.plugins, q);
        let probe_ms = ms(probe_at.elapsed());
        let (request_id, emit) = match stream {
            Some((id, f)) => (id, Some(f)),
            None => (0, None),
        };
        let outcome = run_sources(
            &self.plugins,
            q,
            &self.clip,
            &self.pool,
            &self.in_flight,
            RequestOptions {
                request_id,
                emit,
                probe_items,
            },
        );
        let items = outcome.items;
        let total_ms = ms(started.elapsed());
        let detail: Vec<(&str, f64)> = outcome.sources.iter().map(|s| (s.id, s.run_ms)).collect();
        // 采样未命中时不格式化（明细 Vec 仍有一次几十纳秒的小分配，#21）
        diag::log_search_perf(&diag::SearchPerf {
            req: diag::next_req(),
            qlen: q.chars().count(),
            total_ms,
            probe_ms,
            join_ms: outcome.join_ms,
            clip_wait_ms: outcome
                .sources
                .iter()
                .filter(|s| s.needs_conn)
                .map(|s| s.wait_ms)
                .sum(),
            clip_hold_ms: outcome
                .sources
                .iter()
                .filter(|s| s.needs_conn)
                .map(|s| s.run_ms)
                .sum(),
            sources: &detail,
        });
        items
    }

    /// app_icons 命令后端：icon_key 十进制串批量取图标 data URL（apps 段
    /// 图标按需传输）。解析失败的键静默丢弃——键由后端自己产、前端只透传，
    /// 坏串不值得报错
    pub fn app_icons(&self, keys: &[String]) -> std::collections::HashMap<String, String> {
        let parsed: Vec<u64> = keys.iter().filter_map(|k| k.parse().ok()).collect();
        self.apps
            .index
            .icon_urls(&parsed)
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect()
    }

    /// app_index_state 命令后端：warming/ready 与当前条目数（#23）
    pub fn app_index_state(&self) -> apps::IndexStatus {
        self.apps.index.status()
    }

    /// 工具 Dock 入口清单：按注册序收拢启用插件的 fallback_entry()，附带
    /// PluginMeta 的短名与入口词。停用插件跳过；无 meta 的核心源退回条目标题。
    /// 前端在挂载、呼出与设置页关闭后各拉一次，搜索热路径不再承担可发现性
    pub fn tool_entries(&self) -> Vec<ToolEntry> {
        tool_entries_all(&self.plugins)
    }

    /// 设置页插件清单（仅可开关插件；核心源不列）。
    /// 入口词与捷径关键词的重合随调用现算——捷径是用户数据，装配期缓存会陈旧
    pub fn plugin_states(&self) -> Vec<PluginInfo> {
        let shortcut_words: std::collections::HashSet<String> = self
            .shortcuts
            .list()
            .into_iter()
            .map(|s| s.keyword)
            .collect();
        let conflicts = entry_conflicts(
            self.plugins.iter().filter_map(|p| {
                p.meta()
                    .filter(|m| m.state.load(std::sync::atomic::Ordering::Relaxed))
                    .map(|m| (m.id, m.entries))
            }),
            &shortcut_words,
        );
        self.plugins
            .iter()
            .filter_map(|p| {
                p.meta().map(|m| PluginInfo {
                    id: m.id.to_string(),
                    title: m.title.to_string(),
                    hint: m.hint.to_string(),
                    enabled: m.state.load(std::sync::atomic::Ordering::Relaxed),
                    entries: m.entries.iter().map(|w| w.to_string()).collect(),
                    conflicts: conflicts
                        .get(m.id)
                        .map(|ws| ws.iter().map(|w| w.to_string()).collect())
                        .unwrap_or_default(),
                })
            })
            .collect()
    }

    /// 开关插件：写存档 + 同步原子量（搜索/识别热路径立即生效）
    pub fn set_plugin_enabled(&self, id: &str, on: bool) -> Result<(), String> {
        let conn = self.conn();
        for p in &self.plugins {
            if let Some(meta) = p.meta()
                && meta.id == id
            {
                appconfig::set(&conn, meta.key, if on { "1" } else { "0" })?;
                meta.state.store(on, std::sync::atomic::Ordering::Relaxed);
                return Ok(());
            }
        }
        Err(format!("未知插件：{id}"))
    }
}

/// 插件是否已被停用（无清单 = 核心源 = 恒启用）
fn plugin_off(p: &dyn plugin::Plugin) -> bool {
    p.meta()
        .is_some_and(|m| !m.state.load(std::sync::atomic::Ordering::Relaxed))
}

/// 万能输入框识别：对输入框当前内容逐插件跑 probe（停用插件跳过），
/// 命中条目整体置顶。识别是廉价字符串判定（前缀/字符集检查，256KB 上限），
/// 每次击键跑一遍没有压力
fn probe_all(plugins: &[std::sync::Arc<dyn plugin::Plugin>], q: &str) -> Vec<SearchItem> {
    let mut items = Vec::new();
    for p in plugins {
        if plugin_off(p.as_ref()) {
            continue;
        }
        items.extend(p.probe(q));
    }
    items
}

/// 工具 Dock 入口收集：按注册序取各插件的 fallback_entry()（停用插件跳过——
/// 核心源无 meta 恒过，各插件实现里再自查开关态），并附带 PluginMeta 的短名与
/// 入口词。**只认 fallback_entry()，绝不按 kind 过滤**：probe/detect 产出的
/// 同 kind 条目是内容动作行，归搜索结果，不进 Dock
fn tool_entries_all(plugins: &[std::sync::Arc<dyn plugin::Plugin>]) -> Vec<ToolEntry> {
    let mut out = Vec::new();
    for p in plugins {
        if plugin_off(p.as_ref()) {
            continue;
        }
        let meta = p.meta();
        let label = meta
            .as_ref()
            .map(|m| m.title.to_string())
            .unwrap_or_default();
        let words: Vec<String> = meta
            .as_ref()
            .map(|m| m.entries.iter().map(|w| (*w).to_string()).collect())
            .unwrap_or_default();
        for item in p.fallback_entry() {
            out.push(ToolEntry {
                label: if label.is_empty() {
                    item.title.clone()
                } else {
                    label.clone()
                },
                words: words.clone(),
                item,
            });
        }
    }
    out
}

/// 入口词冲突：返回 插件 id → 冲突入口词。冲突 = 同一词被多个声明方认领，
/// 或唯一认领方与搜索捷径关键词重合（搜索时同词双出条目）。
/// 入参是 (声明方, 词表) 序列 + 捷径关键词集合；是否纳入由调用方先过滤
/// ——停用插件的入口词不会命中，不算真实冲突。输出按词排序保证确定性
fn entry_conflicts<'a>(
    decls: impl IntoIterator<Item = (&'a str, &'a [&'a str])>,
    shortcut_words: &std::collections::HashSet<String>,
) -> std::collections::HashMap<&'a str, Vec<&'a str>> {
    let mut owners: std::collections::HashMap<&'a str, Vec<&'a str>> = Default::default();
    for (id, words) in decls {
        for w in words.iter().copied() {
            owners.entry(w).or_default().push(id);
        }
    }
    let mut out: std::collections::HashMap<&'a str, Vec<&'a str>> = Default::default();
    for (word, ids) in owners {
        if ids.len() == 1 && !shortcut_words.contains(word) {
            continue;
        }
        for id in ids {
            out.entry(id).or_default().push(word);
        }
    }
    for words in out.values_mut() {
        words.sort_unstable();
    }
    out
}

/// 单源耗时（#21）：wait_ms 仅 needs_conn 源有值（等共享连接锁），
/// 其余源并行执行，run_ms 即插件自身耗时
#[derive(Debug)]
struct SourceTiming {
    id: &'static str,
    run_ms: f64,
    wait_ms: f64,
    /// 是否走共享连接锁：锁等待恰为 0 时也要能归入 clip_wait/hold 汇总
    needs_conn: bool,
}

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

type Job = Box<dyn FnOnce() + Send + 'static>;

/// 固定搜索线程池：SearchEngine 装配期创建，Worker 常驻取任务。
/// 池随引擎 Drop（Sender 释放 → Worker recv 返回 Err 退出）。
struct SearchPool {
    tx: mpsc::Sender<Job>,
}

impl SearchPool {
    fn new(workers: usize) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        let rx = Arc::new(Mutex::new(rx));
        for i in 0..workers {
            let rx = Arc::clone(&rx);
            std::thread::Builder::new()
                .name(format!("zap-search-{i}"))
                .spawn(move || {
                    loop {
                        let job = {
                            let guard = rx.lock().expect("search pool poisoned");
                            guard.recv()
                        };
                        match job {
                            Ok(job) => job(),
                            Err(_) => break,
                        }
                    }
                })
                .expect("spawn search worker");
        }
        Self { tx }
    }

    fn submit(&self, job: Job) -> Result<(), Job> {
        self.tx.send(job).map_err(|err| err.0)
    }
}

/// in-flight 占用守卫：源后台任务结束（含提前返回/panic 展开）时自动复位
struct InFlightGuard(Arc<AtomicBool>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn try_acquire(flag: &Arc<AtomicBool>) -> Option<InFlightGuard> {
    flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(|_| InFlightGuard(Arc::clone(flag)))
}

/// 单源执行结果：deadline/completed_at 用于判定"是否在预算内完成"
#[derive(Clone)]
struct SourceResult {
    items: Vec<SearchItem>,
    run_ms: f64,
    wait_ms: f64,
    needs_conn: bool,
    completed_at: Instant,
    deadline: Option<Instant>,
    budget_ms: u64,
}

enum Slot {
    /// 未调度（停用 / 上一请求占用中跳过 / 投递失败）
    Skipped,
    Pending {
        deadline: Option<Instant>,
        budget_ms: u64,
    },
    Done(SourceResult),
}

struct RequestState {
    slots: Vec<Slot>,
    /// 已落入快批的槽位（快批返回后完成的槽位走慢批补发）
    included: Vec<bool>,
    fast_sent: bool,
}

struct RequestShared {
    request_id: u64,
    state: Mutex<RequestState>,
    cv: Condvar,
    probe_items: Vec<SearchItem>,
    emit: Option<EmitFn>,
}

impl RequestShared {
    /// 按注册序拼装快照：probe 置顶 + 各槽位 Done 条目。
    /// only_fast=true 只取快批已收录槽位；false 取全部已到达槽位（慢批补发）
    fn snapshot(&self, st: &RequestState, only_fast: bool) -> Vec<SearchItem> {
        let mut items = self.probe_items.clone();
        for (i, slot) in st.slots.iter().enumerate() {
            if let Slot::Done(done) = slot
                && (!only_fast || st.included[i])
            {
                items.extend(done.items.iter().cloned());
            }
        }
        items
    }
}

struct RequestOptions {
    request_id: u64,
    emit: Option<EmitFn>,
    probe_items: Vec<SearchItem>,
}

struct RunOutcome {
    items: Vec<SearchItem>,
    sources: Vec<SourceTiming>,
    join_ms: f64,
}

fn log_slow_source(request_id: u64, source: &str, run_ms: f64, items: usize, late_ms: f64) {
    diag::log_stage(
        "search_slow",
        run_ms,
        &[
            ("req", request_id.to_string()),
            ("source", source.to_string()),
            ("items", items.to_string()),
            ("late_ms", format!("{late_ms:.2}")),
        ],
    );
}

/// 插件并行编排（#22）：固定线程池 + 分源预算 + in-flight 隔离。
/// - 非 needs_conn 源投递固定池，各带自身预算 deadline；同源上一请求仍在
///   后台时本次直接跳过（不排队不等待），保证慢源不阻塞后续击键
/// - needs_conn 源（apps/clipboard）在当前线程短暂持锁顺序执行，首屏必出
/// - 快批：等待到"所有已调度源完成 **或** 各自预算到期"；只收录预算内
///   完成的槽位，输出严格按注册序（probe 置顶）
/// - 慢批：超时/迟到的源在后台继续，完成后 emit 完整有序快照（含 probe
///   与已收录快批条目，按注册序），带 request_id；空结果不发事件
/// - legacy（emit=None）：不设 deadline，收齐所有已调度源后返回
fn run_sources(
    plugins: &[std::sync::Arc<dyn plugin::Plugin>],
    q: &str,
    clip: &Mutex<Connection>,
    pool: &SearchPool,
    in_flight: &[Arc<AtomicBool>],
    options: RequestOptions,
) -> RunOutcome {
    debug_assert_eq!(in_flight.len(), plugins.len());
    let streaming = options.emit.is_some();
    let request_id = options.request_id;
    let plugin_ids: Vec<&'static str> = plugins.iter().map(|p| p.id()).collect();
    let shared = Arc::new(RequestShared {
        request_id,
        state: Mutex::new(RequestState {
            slots: (0..plugins.len()).map(|_| Slot::Skipped).collect(),
            included: vec![false; plugins.len()],
            fast_sent: false,
        }),
        cv: Condvar::new(),
        probe_items: options.probe_items,
        emit: options.emit,
    });
    let q_shared = Arc::<str>::from(q);
    for (i, p) in plugins.iter().enumerate() {
        if plugin_off(p.as_ref()) || p.needs_conn() {
            continue;
        }
        let Some(guard) = try_acquire(&in_flight[i]) else {
            continue;
        };
        let budget_ms = p.budget_ms();
        let deadline = streaming.then(|| Instant::now() + Duration::from_millis(budget_ms));
        {
            let mut st = shared.state.lock().expect("search state poisoned");
            st.slots[i] = Slot::Pending {
                deadline,
                budget_ms,
            };
        }
        let shared_job = Arc::clone(&shared);
        let plugin = Arc::clone(p);
        let query = Arc::clone(&q_shared);
        let id = p.id();
        let job: Job = Box::new(move || {
            let run_at = Instant::now();
            let items = plugin.search(query.as_ref(), None);
            let run_ms = ms(run_at.elapsed());
            let completed_at = Instant::now();
            drop(guard);
            let item_count = items.len();
            let done = SourceResult {
                items,
                run_ms,
                wait_ms: 0.0,
                needs_conn: false,
                completed_at,
                deadline,
                budget_ms,
            };
            let emit_snapshot = {
                let mut st = shared_job.state.lock().expect("search state poisoned");
                st.slots[i] = Slot::Done(done);
                shared_job.cv.notify_all();
                if st.fast_sent && !st.included[i] && item_count > 0 {
                    Some(shared_job.snapshot(&st, false))
                } else {
                    None
                }
            };
            if let Some(snapshot) = emit_snapshot
                && let Some(emit) = &shared_job.emit
            {
                let late_ms = deadline
                    .map(|d| ms(completed_at.saturating_duration_since(d)))
                    .unwrap_or(0.0);
                emit(SearchPartial {
                    request_id: shared_job.request_id,
                    source: id.to_string(),
                    items: snapshot,
                });
                log_slow_source(shared_job.request_id, id, run_ms, item_count, late_ms);
            }
        });
        if let Err(dropped_job) = pool.submit(job) {
            drop(dropped_job);
            let mut st = shared.state.lock().expect("search state poisoned");
            st.slots[i] = Slot::Skipped;
        }
    }
    // needs_conn 源留在当前线程（rusqlite Connection 非 Sync）；非 conn 源已
    // 投递，两侧并行。锁等待与持有时长分开记（#21）
    for (i, p) in plugins.iter().enumerate() {
        if plugin_off(p.as_ref()) || !p.needs_conn() {
            continue;
        }
        let wait_at = Instant::now();
        let conn = clip.lock().expect("clip db poisoned");
        let wait_ms = ms(wait_at.elapsed());
        let run_at = Instant::now();
        let items = p.search(q, Some(&conn));
        let run_ms = ms(run_at.elapsed());
        let completed_at = Instant::now();
        drop(conn);
        let done = SourceResult {
            items,
            run_ms,
            wait_ms,
            needs_conn: true,
            completed_at,
            deadline: None,
            budget_ms: 0,
        };
        let mut st = shared.state.lock().expect("search state poisoned");
        st.slots[i] = Slot::Done(done);
    }
    let join_at = Instant::now();
    let mut st = shared.state.lock().expect("search state poisoned");
    loop {
        let now = Instant::now();
        let mut next_deadline: Option<Instant> = None;
        let mut wait_any = false;
        for slot in &st.slots {
            if let Slot::Pending { deadline, .. } = slot {
                match deadline {
                    None => wait_any = true,
                    Some(d) if now < *d => {
                        wait_any = true;
                        next_deadline = Some(next_deadline.map_or(*d, |cur| cur.min(*d)));
                    }
                    Some(_) => {}
                }
            }
        }
        if !wait_any {
            break;
        }
        match next_deadline {
            Some(d) => {
                let dur = d.saturating_duration_since(now);
                let (guard, _) = shared
                    .cv
                    .wait_timeout(st, dur)
                    .expect("search state poisoned");
                st = guard;
            }
            None => {
                st = shared.cv.wait(st).expect("search state poisoned");
            }
        }
    }
    let join_ms = ms(join_at.elapsed());
    let mut included = vec![false; plugins.len()];
    let mut timings: Vec<SourceTiming> = Vec::new();
    let mut late: Vec<(&'static str, f64, usize, f64)> = Vec::new();
    for (i, slot) in st.slots.iter().enumerate() {
        match slot {
            Slot::Skipped => {}
            Slot::Pending { budget_ms, .. } => {
                // 仅流式会带着未完成槽位走到这里（legacy 等到全部完成）：按预算记超时降级
                timings.push(SourceTiming {
                    id: plugin_ids[i],
                    run_ms: *budget_ms as f64,
                    wait_ms: 0.0,
                    needs_conn: false,
                });
            }
            Slot::Done(done) => {
                let on_time = !streaming || done.deadline.is_none_or(|d| done.completed_at <= d);
                if on_time {
                    included[i] = true;
                    timings.push(SourceTiming {
                        id: plugin_ids[i],
                        run_ms: done.run_ms,
                        wait_ms: done.wait_ms,
                        needs_conn: done.needs_conn,
                    });
                } else {
                    timings.push(SourceTiming {
                        id: plugin_ids[i],
                        run_ms: done.budget_ms as f64,
                        wait_ms: 0.0,
                        needs_conn: false,
                    });
                    if streaming && !done.items.is_empty() {
                        let late_ms = done
                            .deadline
                            .map(|d| ms(done.completed_at.saturating_duration_since(d)))
                            .unwrap_or(0.0);
                        late.push((plugin_ids[i], done.run_ms, done.items.len(), late_ms));
                    }
                }
            }
        }
    }
    st.included = included;
    let items = shared.snapshot(&st, true);
    let late_snapshot = if late.is_empty() {
        Vec::new()
    } else {
        shared.snapshot(&st, false)
    };
    st.fast_sent = true;
    drop(st);
    if let Some(emit) = &shared.emit {
        for (id, run_ms, item_count, late_ms) in late {
            emit(SearchPartial {
                request_id,
                source: id.to_string(),
                items: late_snapshot.clone(),
            });
            log_slow_source(request_id, id, run_ms, item_count, late_ms);
        }
    }
    RunOutcome {
        items,
        sources: timings,
        join_ms,
    }
}

/// 设置页插件状态
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInfo {
    pub id: String,
    pub title: String,
    pub hint: String,
    pub enabled: bool,
    /// 搜索入口词（声明化，设置页插件卡展示）
    pub entries: Vec<String>,
    /// 入口词冲突（与其他插件或搜索捷径关键词重合，设置页标红提示）
    pub conflicts: Vec<String>,
}

/// 空面板呼出的结果组装：插件对最新剪贴板的识别置顶，其后是最近剪贴板若干条。
/// 识别走库内最新一条——与列表展示同源，识别结果和用户看到的条目必然一致；
/// 记录关闭时库会变陈旧，此时宁可不识别也不误报
fn assemble_opening(
    plugins: &[std::sync::Arc<dyn plugin::Plugin>],
    conn: &Connection,
) -> Vec<SearchItem> {
    let mut items = Vec::new();
    if clipboard::CLIP_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
        && let Some((rowid, text)) = clipboard::latest(conn)
    {
        for p in plugins {
            if plugin_off(p.as_ref()) {
                continue;
            }
            items.extend(p.detect(rowid, &text));
        }
    }
    items.extend(clipboard::search(conn, "", 5));
    items
}

#[cfg(test)]
mod plugin_tests {
    use super::*;
    use std::path::Path;
    use std::sync::Mutex;

    /// 串行化对全局 CLIP_ENABLED 的读改窗口（cargo test 默认多线程并行，
    /// 开关测试与依赖开关态的断言并发会互踩）
    static CLIP_ENABLED_LOCK: Mutex<()> = Mutex::new(());

    /// 只实现识别的最小插件：把收到的 rowid/文本原样写成条目，供装配断言
    struct ProbePlugin;
    impl plugin::Plugin for ProbePlugin {
        fn search(&self, _q: &str, _c: Option<&Connection>) -> Vec<SearchItem> {
            Vec::new()
        }
        fn detect(&self, rowid: i64, text: &str) -> Vec<SearchItem> {
            vec![SearchItem {
                id: format!("probe:{rowid}"),
                title: format!("probe:{text}"),
                subtitle: String::new(),
                kind: "info".into(),
                target: String::new(),
                icon: None,
                icon_key: None,
                pinned: false,
                score: 0.0,
            }]
        }
    }

    /// :memory: 库走 open_db 同一建表路径
    fn mem_conn() -> Connection {
        crate::providers::db::open_db(Path::new(":memory:")).expect("mem db")
    }

    fn insert_clip(conn: &Connection, content: &str) -> i64 {
        conn.execute(
            "INSERT INTO clipboard_history (content, created_at) VALUES (?1, ?2)",
            rusqlite::params![content, 1000],
        )
        .expect("insert");
        conn.query_row("SELECT last_insert_rowid()", [], |r| r.get(0))
            .expect("rowid")
    }

    #[test]
    fn 空库呼出不识别只返回空列表() {
        let conn = mem_conn();
        let plugins: Vec<std::sync::Arc<dyn plugin::Plugin>> =
            vec![std::sync::Arc::new(ProbePlugin)];
        let items = super::assemble_opening(&plugins, &conn);
        assert!(items.is_empty(), "无历史时不应有识别条目：{items:?}");
    }

    #[test]
    fn 识别条目置顶且基于最新一条() {
        let _serial = CLIP_ENABLED_LOCK.lock().unwrap();
        let conn = mem_conn();
        insert_clip(&conn, "{\"a\":1}");
        insert_clip(&conn, "[1,2,3]");
        let plugins: Vec<std::sync::Arc<dyn plugin::Plugin>> =
            vec![std::sync::Arc::new(ProbePlugin)];
        let items = super::assemble_opening(&plugins, &conn);
        assert_eq!(items[0].id, "probe:2", "识别条目应置顶且携带最新行号");
        assert_eq!(items[0].title, "probe:[1,2,3]");
        assert_eq!(items.len(), 3, "识别 1 条 + 最近剪贴板 2 条");
        assert_eq!(items[1].kind, "clip");
        assert_eq!(items[2].kind, "clip");
    }

    #[test]
    fn 记录关闭时跳过识别但仍展示最近剪贴板() {
        let _serial = CLIP_ENABLED_LOCK.lock().unwrap();
        let conn = mem_conn();
        insert_clip(&conn, "{\"a\":1}");
        let plugins: Vec<std::sync::Arc<dyn plugin::Plugin>> =
            vec![std::sync::Arc::new(ProbePlugin)];
        clipboard::CLIP_ENABLED.store(false, std::sync::atomic::Ordering::Relaxed);
        let items = super::assemble_opening(&plugins, &conn);
        clipboard::CLIP_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(
            items.iter().all(|i| i.kind == "clip"),
            "关闭记录时不应出现识别条目：{items:?}"
        );
        assert_eq!(items.len(), 1);
    }

    /// 万能输入框 probe 的循环级测试件：带可开关清单的 probe 源。
    /// 刻意不用 json/tool 真插件——它们的停用测试在别的模块翻转全局原子量，
    /// 与这里的读并发会互踩（跨模块没有共享串行锁）
    struct ProbeQPlugin {
        tag: &'static str,
        switch: &'static std::sync::atomic::AtomicBool,
    }
    static PROBE_Q_A: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
    static PROBE_Q_B: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

    impl plugin::Plugin for ProbeQPlugin {
        fn search(&self, _q: &str, _c: Option<&Connection>) -> Vec<SearchItem> {
            Vec::new()
        }
        fn meta(&self) -> Option<plugin::PluginMeta> {
            Some(plugin::PluginMeta {
                id: self.tag,
                title: self.tag,
                hint: "",
                key: "",
                default_on: true,
                state: self.switch,
                entries: &[],
            })
        }
        fn probe(&self, text: &str) -> Vec<SearchItem> {
            vec![SearchItem {
                id: format!("{}:{text}", self.tag),
                title: self.tag.to_string(),
                subtitle: String::new(),
                kind: "info".into(),
                target: "q".into(),
                icon: None,
                icon_key: None,
                pinned: false,
                score: 0.0,
            }]
        }
        fn fallback_entry(&self) -> Vec<SearchItem> {
            if self.switch.load(std::sync::atomic::Ordering::Relaxed) {
                vec![SearchItem {
                    id: format!("{}:fallback", self.tag),
                    title: self.tag.to_string(),
                    subtitle: String::new(),
                    kind: "info".into(),
                    target: String::new(),
                    icon: None,
                    icon_key: None,
                    pinned: false,
                    score: 0.0,
                }]
            } else {
                Vec::new()
            }
        }
    }

    #[test]
    fn 万能输入框probe聚合并跳过停用插件() {
        let _serial = CLIP_ENABLED_LOCK.lock().unwrap();
        PROBE_Q_A.store(true, std::sync::atomic::Ordering::Relaxed);
        PROBE_Q_B.store(false, std::sync::atomic::Ordering::Relaxed);
        let plugins: Vec<std::sync::Arc<dyn plugin::Plugin>> = vec![
            std::sync::Arc::new(ProbeQPlugin {
                tag: "qa",
                switch: &PROBE_Q_A,
            }),
            std::sync::Arc::new(ProbeQPlugin {
                tag: "qb",
                switch: &PROBE_Q_B,
            }),
        ];
        let items = probe_all(&plugins, "任意内容");
        assert_eq!(items.len(), 1, "停用插件的 probe 应被跳过");
        assert_eq!(items[0].id, "qa:任意内容");
        assert_eq!(items[0].target, "q");
        PROBE_Q_B.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[test]
    fn dock入口按注册序拼接且跳过停用插件() {
        let _serial = CLIP_ENABLED_LOCK.lock().unwrap();
        PROBE_Q_A.store(true, std::sync::atomic::Ordering::Relaxed);
        PROBE_Q_B.store(true, std::sync::atomic::Ordering::Relaxed);
        let plugins: Vec<std::sync::Arc<dyn plugin::Plugin>> = vec![
            std::sync::Arc::new(ProbeQPlugin {
                tag: "qa",
                switch: &PROBE_Q_A,
            }),
            std::sync::Arc::new(ProbeQPlugin {
                tag: "qb",
                switch: &PROBE_Q_B,
            }),
        ];
        let entries = tool_entries_all(&plugins);
        assert_eq!(
            entries
                .iter()
                .map(|e| e.item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["qa:fallback", "qb:fallback"],
            "Dock 入口应按注册序拼接"
        );
        // 红线：probe 产出的内容动作行（id 带 query 文本）不得混入 Dock
        assert!(
            entries.iter().all(|e| !e.item.id.contains("任意内容")),
            "Dock 入口只认 fallback_entry()，probe 内容行须留在列表"
        );
        assert_eq!(entries[0].label, "qa", "短名取 PluginMeta.title");
        PROBE_Q_B.store(false, std::sync::atomic::Ordering::Relaxed);
        let entries = tool_entries_all(&plugins);
        assert_eq!(
            entries
                .iter()
                .map(|e| e.item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["qa:fallback"],
            "停用插件的 Dock 入口应被跳过"
        );
        PROBE_Q_B.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[test]
    fn 入口词冲突_插件间重合与捷径重合() {
        let decls = [("a", &["alpha", "beta"][..]), ("b", &["beta", "gamma"][..])];
        // 插件间重合：beta 归 a 与 b；独占词不算冲突
        let no_shortcuts: std::collections::HashSet<String> = Default::default();
        let c = entry_conflicts(decls, &no_shortcuts);
        assert_eq!(c.get("a"), Some(&vec!["beta"]));
        assert_eq!(c.get("b"), Some(&vec!["beta"]));
        assert!(!c.contains_key("alpha") && !c.contains_key("gamma"));
        // 与捷径关键词重合：唯一认领方 gamma 也算冲突
        let mut sw = std::collections::HashSet::new();
        sw.insert("gamma".to_string());
        let c = entry_conflicts(decls, &sw);
        assert_eq!(c.get("b"), Some(&vec!["beta", "gamma"]));
        assert_eq!(c.get("a"), Some(&vec!["beta"]));
    }

    /// 会合探针源：并行执行与保序断言用。两实例共用一个会合门，两路都到齐才放行——
    /// 会合成功即证明真并行；被串行执行则第一路等不到第二路，超时判负。不拿挂钟当
    /// 判据：CI 负载会把 80ms×2 的并行拖到 199ms，紧上界断言在那里假红（2026-11-09）。
    /// 门用 Mutex+Condvar 手搭——std Barrier 的 wait_timeout 尚未稳定
    struct TagPlugin {
        tag: &'static str,
        gate: std::sync::Arc<(Mutex<u8>, std::sync::Condvar)>,
        met: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl plugin::Plugin for TagPlugin {
        fn search(&self, _q: &str, _c: Option<&Connection>) -> Vec<SearchItem> {
            let (arrived, cv) = &*self.gate;
            let mut n = arrived.lock().expect("gate poisoned");
            *n += 1;
            cv.notify_all();
            let (guard, r) = cv
                .wait_timeout_while(n, std::time::Duration::from_secs(5), |n| *n < 2)
                .expect("gate poisoned");
            self.met
                .store(!r.timed_out(), std::sync::atomic::Ordering::Relaxed);
            drop(guard);
            vec![SearchItem {
                id: format!("tag:{}", self.tag),
                title: self.tag.to_string(),
                subtitle: String::new(),
                kind: "info".into(),
                target: String::new(),
                icon: None,
                icon_key: None,
                pinned: false,
                score: 0.0,
            }]
        }
    }

    /// needs_conn 探针：断言引擎真的传入了连接
    struct ConnTagPlugin {
        tag: &'static str,
    }
    impl plugin::Plugin for ConnTagPlugin {
        fn needs_conn(&self) -> bool {
            true
        }
        fn search(&self, _q: &str, c: Option<&Connection>) -> Vec<SearchItem> {
            assert!(c.is_some(), "needs_conn 插件必须拿到连接");
            vec![SearchItem {
                id: format!("tag:{}", self.tag),
                title: self.tag.to_string(),
                subtitle: String::new(),
                kind: "info".into(),
                target: String::new(),
                icon: None,
                icon_key: None,
                pinned: false,
                score: 0.0,
            }]
        }
    }

    fn test_item(id: impl Into<String>) -> SearchItem {
        SearchItem {
            id: id.into(),
            title: String::new(),
            subtitle: String::new(),
            kind: "info".into(),
            target: String::new(),
            icon: None,
            icon_key: None,
            pinned: false,
            score: 0.0,
        }
    }

    /// 可开闸释放的等待门：测试可控慢源都不靠长睡眠卡时序
    struct Gate {
        open: Mutex<bool>,
        cv: Condvar,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                open: Mutex::new(false),
                cv: Condvar::new(),
            })
        }
        fn wait(&self) {
            let mut open = self.open.lock().expect("gate poisoned");
            while !*open {
                open = self.cv.wait(open).expect("gate poisoned");
            }
        }
        fn release(&self) {
            *self.open.lock().expect("gate poisoned") = true;
            self.cv.notify_all();
        }
    }

    /// 可配预算/延迟/闸门的测试源
    struct BudgetPlugin {
        name: &'static str,
        budget_ms: u64,
        delay_ms: u64,
        gate: Option<Arc<Gate>>,
        emit_item: bool,
    }

    impl plugin::Plugin for BudgetPlugin {
        fn id(&self) -> &'static str {
            self.name
        }
        fn budget_ms(&self) -> u64 {
            self.budget_ms
        }
        fn search(&self, _q: &str, _c: Option<&Connection>) -> Vec<SearchItem> {
            if let Some(gate) = &self.gate {
                gate.wait();
            }
            if self.delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(self.delay_ms));
            }
            if self.emit_item {
                vec![test_item(format!("{}:item", self.name))]
            } else {
                Vec::new()
            }
        }
    }

    /// 编排测试台：固定池 + 共享 in_flight + 事件收集通道
    struct Harness {
        plugins: Vec<std::sync::Arc<dyn plugin::Plugin>>,
        clip: Mutex<Connection>,
        pool: SearchPool,
        in_flight: Vec<std::sync::Arc<AtomicBool>>,
        tx: mpsc::Sender<SearchPartial>,
        rx: mpsc::Receiver<SearchPartial>,
    }

    impl Harness {
        fn new(plugins: Vec<std::sync::Arc<dyn plugin::Plugin>>) -> Self {
            let (tx, rx) = mpsc::channel();
            let in_flight = (0..plugins.len())
                .map(|_| std::sync::Arc::new(AtomicBool::new(false)))
                .collect();
            Self {
                plugins,
                clip: Mutex::new(mem_conn()),
                pool: SearchPool::new(super::SEARCH_POOL_WORKERS),
                in_flight,
                tx,
                rx,
            }
        }

        fn run(&self, q: &str, request_id: u64, streaming: bool) -> RunOutcome {
            self.run_probe(q, request_id, streaming, Vec::new())
        }

        fn run_probe(
            &self,
            q: &str,
            request_id: u64,
            streaming: bool,
            probe_items: Vec<SearchItem>,
        ) -> RunOutcome {
            let tx = self.tx.clone();
            let emit = streaming.then(|| {
                Arc::new(move |p: SearchPartial| {
                    let _ = tx.send(p);
                }) as EmitFn
            });
            super::run_sources(
                &self.plugins,
                q,
                &self.clip,
                &self.pool,
                &self.in_flight,
                RequestOptions {
                    request_id,
                    emit,
                    probe_items,
                },
            )
        }

        fn recv_partial(&self, timeout_ms: u64) -> SearchPartial {
            self.rx
                .recv_timeout(Duration::from_millis(timeout_ms))
                .expect("应收到慢批事件")
        }
    }

    fn ids(items: &[SearchItem]) -> Vec<&str> {
        items.iter().map(|i| i.id.as_str()).collect()
    }

    #[test]
    fn 并行插件执行保持注册顺序且真并行() {
        // 普通/需连接/普通交错注册；两个会合探针只有真并行才能一起过门
        let gate = Arc::new((Mutex::new(0u8), Condvar::new()));
        let met_a = Arc::new(AtomicBool::new(false));
        let met_b = Arc::new(AtomicBool::new(false));
        let plugins: Vec<std::sync::Arc<dyn plugin::Plugin>> = vec![
            Arc::new(TagPlugin {
                tag: "a",
                gate: std::sync::Arc::clone(&gate),
                met: std::sync::Arc::clone(&met_a),
            }),
            Arc::new(ConnTagPlugin { tag: "conn" }),
            Arc::new(TagPlugin {
                tag: "b",
                gate: std::sync::Arc::clone(&gate),
                met: std::sync::Arc::clone(&met_b),
            }),
        ];
        let harness = Harness::new(plugins);
        let outcome = harness.run("x", 0, false);
        let got = ids(&outcome.items);
        assert_eq!(
            got,
            vec!["tag:a", "tag:conn", "tag:b"],
            "并行执行输出应保持注册顺序"
        );
        assert_eq!(outcome.sources.len(), 3, "每个启用的源都应有一条计时");
        assert!(
            met_a.load(Ordering::Relaxed) && met_b.load(Ordering::Relaxed),
            "两个探针应在会合门上相遇（超时 = 被串行执行）"
        );
    }

    #[test]
    fn 单源计时按注册序且覆盖耗时长() {
        struct SlowPlugin {
            name: &'static str,
            delay_ms: u64,
            needs_conn: bool,
        }
        impl plugin::Plugin for SlowPlugin {
            fn id(&self) -> &'static str {
                self.name
            }
            fn needs_conn(&self) -> bool {
                self.needs_conn
            }
            fn search(&self, _q: &str, _c: Option<&Connection>) -> Vec<SearchItem> {
                std::thread::sleep(Duration::from_millis(self.delay_ms));
                Vec::new()
            }
        }
        let plugins: Vec<std::sync::Arc<dyn plugin::Plugin>> = vec![
            Arc::new(SlowPlugin {
                name: "plain",
                delay_ms: 0,
                needs_conn: false,
            }),
            Arc::new(SlowPlugin {
                name: "db",
                delay_ms: 5,
                needs_conn: true,
            }),
        ];
        let harness = Harness::new(plugins);
        let outcome = harness.run("x", 0, false);
        assert!(outcome.items.is_empty());
        let got: Vec<&str> = outcome.sources.iter().map(|t| t.id).collect();
        assert_eq!(got, vec!["plain", "db"], "计时按注册序，不按完成顺序");
        let db = outcome.sources.iter().find(|t| t.id == "db").unwrap();
        assert!(db.run_ms >= 4.0, "5ms 延迟应被记到 run_ms：{db:?}");
        assert!(db.wait_ms >= 0.0 && outcome.join_ms >= 0.0);
    }

    #[test]
    fn 分源预算与基线一致() {
        use crate::providers::plugin::Plugin as _;
        use crate::providers::{files::FilesPlugin, web::WebPlugin, winsys::WinsysPlugin};
        assert_eq!(FilesPlugin.budget_ms(), 150, "files 预算 150ms");
        assert_eq!(WinsysPlugin.budget_ms(), 80, "winsys 预算 80ms");
        assert_eq!(WebPlugin.budget_ms(), 50, "其余慢源默认预算 50ms");
    }

    #[test]
    fn 超时源快批降级且后台补发有序快照() {
        let harness = Harness::new(vec![
            Arc::new(BudgetPlugin {
                name: "slow",
                budget_ms: 25,
                delay_ms: 400,
                gate: None,
                emit_item: true,
            }),
            Arc::new(BudgetPlugin {
                name: "fast",
                budget_ms: 50,
                delay_ms: 0,
                gate: None,
                emit_item: true,
            }),
        ]);
        let started = Instant::now();
        let outcome = harness.run_probe("x", 42, true, vec![test_item("probe:q")]);
        let elapsed_ms = ms(started.elapsed());
        assert_eq!(
            ids(&outcome.items),
            vec!["probe:q", "fast:item"],
            "快批只含预算内源，probe 置顶"
        );
        assert!(
            elapsed_ms < 300.0,
            "慢源 400ms 不应阻塞快批（预算 25ms）：{elapsed_ms}ms"
        );
        let slow = outcome.sources.iter().find(|s| s.id == "slow").unwrap();
        assert_eq!(slow.run_ms, 25.0, "超时源按预算记耗时");
        let partial = harness.recv_partial(2000);
        assert_eq!(partial.request_id, 42);
        assert_eq!(partial.source, "slow");
        assert_eq!(
            ids(&partial.items),
            vec!["probe:q", "slow:item", "fast:item"],
            "慢批补发完整快照按注册序合并"
        );
    }

    #[test]
    fn 慢批乱序到达时快照始终按注册序() {
        let gate_a = Gate::new();
        let gate_b = Gate::new();
        let harness = Harness::new(vec![
            Arc::new(BudgetPlugin {
                name: "slow_a",
                budget_ms: 25,
                delay_ms: 0,
                gate: Some(Arc::clone(&gate_a)),
                emit_item: true,
            }),
            Arc::new(BudgetPlugin {
                name: "fast",
                budget_ms: 50,
                delay_ms: 0,
                gate: None,
                emit_item: true,
            }),
            Arc::new(BudgetPlugin {
                name: "slow_b",
                budget_ms: 25,
                delay_ms: 0,
                gate: Some(Arc::clone(&gate_b)),
                emit_item: true,
            }),
        ]);
        let outcome = harness.run("x", 7, true);
        assert_eq!(ids(&outcome.items), vec!["fast:item"]);
        // 后注册的 b 先到：只插到自己的源位次（fast 之后）
        gate_b.release();
        let first = harness.recv_partial(2000);
        assert_eq!(first.request_id, 7);
        assert_eq!(first.source, "slow_b");
        assert_eq!(ids(&first.items), vec!["fast:item", "slow_b:item"]);
        // 先注册的 a 后到：快照仍按注册序（a 在 fast 之前）
        gate_a.release();
        let second = harness.recv_partial(2000);
        assert_eq!(second.source, "slow_a");
        assert_eq!(
            ids(&second.items),
            vec!["slow_a:item", "fast:item", "slow_b:item"]
        );
        assert!(harness.rx.try_recv().is_err(), "不应有额外重复事件");
    }

    #[test]
    fn 源占用期间下一请求跳过且旧慢批带旧请求号() {
        let gate = Gate::new();
        let harness = Harness::new(vec![Arc::new(BudgetPlugin {
            name: "slow",
            budget_ms: 80,
            delay_ms: 0,
            gate: Some(Arc::clone(&gate)),
            emit_item: true,
        })]);
        let first = harness.run("x", 1, true);
        assert!(first.items.is_empty());
        assert_eq!(first.sources.len(), 1);
        assert_eq!(first.sources[0].run_ms, 80.0, "首请求按预算超时");
        // 慢源仍被首请求占用：第二请求立刻跳过该源，不排队不等待预算
        let second = harness.run("x", 2, true);
        assert!(second.items.is_empty());
        assert!(
            second.sources.is_empty(),
            "占用中的源应跳过，快批不等待其预算"
        );
        gate.release();
        let partial = harness.recv_partial(2000);
        assert_eq!(partial.request_id, 1, "后台补发属于首请求");
        assert_eq!(ids(&partial.items), vec!["slow:item"]);
        assert!(
            harness.rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "新请求不应收到旧请求的慢批"
        );
    }

    #[test]
    fn 旧接口收齐所有源不丢超预算结果() {
        let harness = Harness::new(vec![
            Arc::new(BudgetPlugin {
                name: "slow",
                budget_ms: 20,
                delay_ms: 100,
                gate: None,
                emit_item: true,
            }),
            Arc::new(BudgetPlugin {
                name: "fast",
                budget_ms: 20,
                delay_ms: 0,
                gate: None,
                emit_item: true,
            }),
        ]);
        let started = Instant::now();
        let outcome = harness.run("x", 0, false);
        let elapsed_ms = ms(started.elapsed());
        assert_eq!(
            ids(&outcome.items),
            vec!["slow:item", "fast:item"],
            "兼容路径必须收齐所有已调度源"
        );
        assert!(elapsed_ms >= 80.0, "应等慢源实际完成：{elapsed_ms}ms");
        let slow = outcome.sources.iter().find(|s| s.id == "slow").unwrap();
        assert!(slow.run_ms >= 80.0, "计时记真实耗时：{slow:?}");
        assert!(
            harness.rx.try_recv().is_err(),
            "兼容路径（无 requestId）不发慢批事件"
        );
    }

    #[test]
    fn 迟到但先于快批完成的结果走慢批补发() {
        let harness = Harness::new(vec![
            Arc::new(BudgetPlugin {
                name: "late",
                budget_ms: 5,
                delay_ms: 80,
                gate: None,
                emit_item: true,
            }),
            Arc::new(BudgetPlugin {
                name: "ontime",
                budget_ms: 4000,
                delay_ms: 250,
                gate: None,
                emit_item: true,
            }),
        ]);
        let outcome = harness.run("x", 9, true);
        assert_eq!(
            ids(&outcome.items),
            vec!["ontime:item"],
            "超出自有预算的迟到源不进快批"
        );
        let partial = harness.recv_partial(500);
        assert_eq!(partial.request_id, 9);
        assert_eq!(partial.source, "late");
        assert_eq!(
            ids(&partial.items),
            vec!["late:item", "ontime:item"],
            "迟到源以慢批完整快照补发"
        );
        let late = outcome.sources.iter().find(|s| s.id == "late").unwrap();
        assert_eq!(late.run_ms, 5.0, "快批日志记其预算而非真实耗时");
        let ontime = outcome.sources.iter().find(|s| s.id == "ontime").unwrap();
        assert!(ontime.run_ms >= 200.0);
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;
    use std::sync::Mutex;

    /// #25 锁纪律回归一：告警判据是纯函数——等待或持有任一超阈值才响。
    /// 阈值以下的锁抖动不刷日志，否则长会话里全是噪音、真正的占用反而看不见
    #[test]
    fn 锁告警判据按阈值分叉() {
        assert!(!lock_warn(1.0, 1.0), "正常抖动不告警");
        assert!(lock_warn(LOCK_WAIT_WARN_MS, 0.0), "等锁超阈值要告警");
        assert!(lock_warn(0.0, LOCK_HOLD_WARN_MS), "持锁超阈值要告警");
    }

    /// #25 锁纪律回归二：等锁时长必须被真的计到（此前命令层完全没有现场可查）。
    /// 另一个线程持锁 120ms，本线程拿到锁时的等待时长应被记下
    #[test]
    fn 等锁时长被计时() {
        let m = std::sync::Arc::new(Mutex::new(Connection::open_in_memory().unwrap()));
        let held = m.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let m2 = std::sync::Arc::clone(&m);
        std::thread::spawn(move || {
            let at = Instant::now();
            let guard = m2.lock().unwrap();
            let cg = ClipGuard::new(guard, ms(at.elapsed()));
            tx.send(cg.waited_ms()).unwrap();
        });
        std::thread::sleep(Duration::from_millis(120));
        drop(held);
        let waited = rx.recv().unwrap();
        assert!(waited >= 100.0, "等锁时长应被计到：{waited}ms");
    }

    /// #25 锁纪律回归三：守卫 Deref 到 Connection——全部既有调用点
    /// （&conn 传参、method 调用、drop(conn)）都靠这条契约，改动即断
    #[test]
    fn 锁守卫可直接当连接用() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t(a)").unwrap();
        let m = Mutex::new(conn);
        let guard = ClipGuard::new(m.lock().unwrap(), 0.0);
        guard.execute_batch("INSERT INTO t VALUES(1)").unwrap();
        let n: i64 = guard
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "守卫应把方法调用透传到连接");
    }
}
