use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::{Connection, params};

use super::SearchItem;
use super::appwatch::{
    FALLBACK_RECONCILE_INTERVAL, FULL_REFRESH_INTERVAL, WATCH_DEBOUNCE, WATCH_RETRY,
    WATCH_WAIT_TIMEOUT,
};
use super::icons::{ComScope, extract_icon_png, extract_uwp_icon_com_ready, to_data_url};
use super::util::{now_ms, wide};

/// 面板呼出刷新的节流间隔：仅「最近文件」仍使用；应用索引改由目录监听 +
/// 低频兜底驱动，不再随面板呼出全量重扫（#23）
pub(crate) const REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(10);

/// 图标提取失败负缓存退避：首次失败 1 小时后重试，之后逐次翻倍，上限 24 小时；
/// 标记持久化到 `<cache>/<icon_key>.fail`，跨会话生效，避免每次启动重试坏条目
const ICON_RETRY_BASE_MS: u64 = 60 * 60 * 1000;
const ICON_RETRY_MAX_MS: u64 = 24 * 60 * 60 * 1000;
/// 调度器单次最长等待：兜底定时器计算之外的保险上限（停止经通道即时唤醒）
const MAX_COORD_WAIT: Duration = Duration::from_secs(1);

/// 应用索引就绪状态（#23）：空表起步的首扫未完成时 state = "warming"，
/// 前端据此在空结果时提示「索引中」并在转 ready 后触发重搜
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct IndexStatus {
    pub state: &'static str,
    pub entries: usize,
}

/// 本地应用索引：开始菜单 .lnk 增量对账 + AppsFolder 低频全量 + 目录监听。
/// - 搜索读 `entries` 的 Arc 快照（短读克隆），刷新/回填只做 Arc 热替换；
/// - `icons` 独立成表：图标回填只写这张表，不再深拷贝整张条目表；
/// - 拼音形态按应用名缓存（`forms`），重扫/同名应用复用不重算。
pub struct AppIndex {
    roots: Vec<PathBuf>,
    cache: Option<PathBuf>,
    /// 是否收录 UWP/商店应用（测试关闭，避免依赖本机 AppsFolder）
    uwp: bool,
    /// 单飞扫描门：所有全量/增量对账互斥（协调线程与手动 refresh）
    scan_lock: Mutex<()>,
    /// 防止全量重扫并发叠加：上一次未完成时跳过本次
    refreshing: AtomicBool,
    /// 发布后的合并索引快照（开始菜单 .lnk + AppsFolder 去重合并）
    entries: RwLock<Arc<Vec<AppEntry>>>,
    /// 开始菜单 .lnk 原始条目快照（增量对账复用）
    start_entries: RwLock<Arc<Vec<AppEntry>>>,
    /// AppsFolder 原始条目快照（低频刷新后与开始菜单合并去重）
    uwp_entries: RwLock<Arc<Vec<AppEntry>>>,
    /// 图标表：icon_key → PNG data URL；与 entries 分离，回填短写锁插入
    icons: RwLock<HashMap<u64, String>>,
    /// 应用名 → 匹配形态缓存：同名/重扫不重算拼音
    forms: Mutex<HashMap<String, super::MatchForms>>,
    /// 就绪状态：0 = warming（首扫未完成），1 = ready
    ready: AtomicU8,
    /// 停止标志：Drop/shutdown 置位，协调线程、监听线程与图标回填都会退出
    stop: Arc<AtomicBool>,
    /// 协调线程唤醒通道（停止信号走这里即时唤醒）
    wake_tx: Mutex<Option<Sender<CoordEvent>>>,
    coordinator: Mutex<Option<JoinHandle<()>>>,
    started: AtomicBool,
    /// 不健康的目录监听数（>0 时调度器退化到 10s 低频增量对账）
    watch_unhealthy: Arc<AtomicUsize>,
    /// 图标回填单飞 + dirty 标记：批次进行中再次请求会在 tail 补一轮
    icon_running: AtomicBool,
    icon_dirty: AtomicBool,
    #[cfg(test)]
    counters: ScanCounters,
    #[cfg(test)]
    forms_computed: AtomicUsize,
    #[cfg(test)]
    pause_before_publish: Mutex<Option<Arc<PublishPause>>>,
}

#[derive(Clone)]
struct AppEntry {
    name: String,
    path: String,
    /// 图标缓存键（路径+mtime 哈希）；图标本体在 AppIndex::icons 表
    icon_key: u64,
    /// 名称的匹配形态（小写/拼音全拼/首字母），按名缓存
    forms: super::MatchForms,
}

/// 扫描原始描述：只含可比较字段，图标/拼音/旧条目复用统一在 build_entries 做
struct RawEntry {
    name: String,
    path: String,
    icon_key: u64,
}

struct Built {
    entries: Vec<AppEntry>,
    loaded_icons: HashMap<u64, String>,
    added: usize,
    removed: usize,
    changed: usize,
}

struct RefreshOutcome;

enum CoordEvent {
    WatchChanged,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoordAction {
    Reconcile,
    FullRefresh,
}

/// 应用索引调度状态机（纯状态、可注入 now 做确定性测试）：
/// - 监听事件去抖 300ms → 增量对账；
/// - 监听不健康时每 10s 低频增量对账兜底（不静默停摆）；
/// - 每 5 分钟全量刷新（AppsFolder COM + 开始菜单）；
/// - 无事件/无到期项时不做任何扫描——面板呼出不再触发重扫。
struct Scheduler {
    last_start_scan: Instant,
    last_full: Instant,
    debounce_deadline: Option<Instant>,
}

impl Scheduler {
    fn new(now: Instant) -> Self {
        Self {
            last_start_scan: now,
            last_full: now,
            debounce_deadline: None,
        }
    }

    /// 收到目录变化：窗口期内的连续事件合并为一次（不延长已排队窗口）
    fn on_watch_event(&mut self, now: Instant) {
        if self.debounce_deadline.is_none() {
            self.debounce_deadline = Some(now + WATCH_DEBOUNCE);
        }
    }

    fn take_action(&mut self, now: Instant, watcher_unhealthy: bool) -> Option<CoordAction> {
        if now.saturating_duration_since(self.last_full) >= FULL_REFRESH_INTERVAL {
            self.last_full = now;
            self.last_start_scan = now;
            self.debounce_deadline = None;
            return Some(CoordAction::FullRefresh);
        }
        if self
            .debounce_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.debounce_deadline = None;
            self.last_start_scan = now;
            return Some(CoordAction::Reconcile);
        }
        if watcher_unhealthy
            && now.saturating_duration_since(self.last_start_scan) >= FALLBACK_RECONCILE_INTERVAL
        {
            self.last_start_scan = now;
            return Some(CoordAction::Reconcile);
        }
        None
    }

    fn next_wait(&self, now: Instant, watcher_unhealthy: bool) -> Duration {
        let mut next = self.last_full + FULL_REFRESH_INTERVAL;
        if let Some(deadline) = self.debounce_deadline {
            next = next.min(deadline);
        }
        if watcher_unhealthy {
            next = next.min(self.last_start_scan + FALLBACK_RECONCILE_INTERVAL);
        }
        next.saturating_duration_since(now).min(MAX_COORD_WAIT)
    }
}

#[cfg(test)]
#[derive(Default)]
struct ScanCounters {
    full_scans: AtomicUsize,
    reconciles: AtomicUsize,
    start_walks: AtomicUsize,
    prune_runs: AtomicUsize,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ScanCounts {
    full_scans: usize,
    reconciles: usize,
    start_walks: usize,
    prune_runs: usize,
}

#[cfg(test)]
struct PublishPause {
    entered: std::sync::Barrier,
    release: std::sync::Barrier,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn rlock<T>(l: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(|e| e.into_inner())
}

fn wlock<T>(l: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    l.write().unwrap_or_else(|e| e.into_inner())
}

impl AppIndex {
    /// 同步全量扫描（诊断/冒烟用；生产路径走 empty+warm 后台化）
    #[allow(dead_code)]
    pub fn scan(cache_dir: Option<&Path>) -> Self {
        Self::new(
            Self::default_roots(),
            cache_dir.map(Path::to_path_buf),
            true,
        )
    }

    fn default_roots() -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Ok(p) = std::env::var("APPDATA") {
            roots.push(PathBuf::from(p).join(r"Microsoft\Windows\Start Menu\Programs"));
        }
        if let Ok(p) = std::env::var("PROGRAMDATA") {
            roots.push(PathBuf::from(p).join(r"Microsoft\Windows\Start Menu\Programs"));
        }
        roots
    }

    /// 该路径是否在当前应用索引中：admin 提权的来源校验用。
    /// 只比对结果项原始的 .lnk / exe 路径，不做 lnk 解析（索引里存的就是它）。
    pub fn contains_path(&self, path: &str) -> bool {
        rlock(&self.entries)
            .iter()
            .any(|e| e.path.eq_ignore_ascii_case(path))
    }

    fn base(roots: Vec<PathBuf>, cache: Option<PathBuf>, uwp: bool) -> Self {
        Self {
            roots,
            cache,
            uwp,
            scan_lock: Mutex::new(()),
            refreshing: AtomicBool::new(false),
            entries: RwLock::new(Arc::new(Vec::new())),
            start_entries: RwLock::new(Arc::new(Vec::new())),
            uwp_entries: RwLock::new(Arc::new(Vec::new())),
            icons: RwLock::new(HashMap::new()),
            forms: Mutex::new(HashMap::new()),
            ready: AtomicU8::new(0),
            stop: Arc::new(AtomicBool::new(false)),
            wake_tx: Mutex::new(None),
            coordinator: Mutex::new(None),
            started: AtomicBool::new(false),
            watch_unhealthy: Arc::new(AtomicUsize::new(0)),
            icon_running: AtomicBool::new(false),
            icon_dirty: AtomicBool::new(false),
            #[cfg(test)]
            counters: ScanCounters::default(),
            #[cfg(test)]
            forms_computed: AtomicUsize::new(0),
            #[cfg(test)]
            pause_before_publish: Mutex::new(None),
        }
    }

    /// 空表初始化（warming）：首扫挪后台由 warm 启动协调线程完成，
    /// setup 不再被目录树 + UWP COM + 图标缓存读阻塞
    pub fn empty(cache_dir: Option<&Path>) -> Self {
        Self::base(
            Self::default_roots(),
            cache_dir.map(Path::to_path_buf),
            true,
        )
    }

    #[cfg(test)]
    fn empty_for_test(roots: Vec<PathBuf>, cache: Option<PathBuf>, uwp: bool) -> Self {
        Self::base(roots, cache, uwp)
    }

    /// 后台首扫 + 常驻协调（#23）：启动监听线程后执行首扫（COM 线程内只
    /// 初始化一次），之后按调度器处理目录事件增量对账、不健康兜底与低频全量。
    pub fn warm(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        *lock(&self.wake_tx) = Some(tx.clone());
        let weak = Arc::downgrade(self);
        let stop = self.stop.clone();
        let unhealthy = self.watch_unhealthy.clone();
        let roots = self.roots.clone();
        let uwp = self.uwp;
        let spawned = std::thread::Builder::new()
            .name("zap-app-index".into())
            .spawn(move || {
                run_coordinator(weak, stop, tx, rx, roots, uwp, unhealthy);
            });
        match spawned {
            Ok(handle) => *lock(&self.coordinator) = Some(handle),
            Err(e) => {
                self.started.store(false, Ordering::SeqCst);
                super::diag::log_warn(&format!("app index\t协调线程启动失败：{e}"));
                let _ = self.refresh();
                self.ready.store(1, Ordering::Release);
            }
        }
    }

    /// 停止协调线程/监听/图标回填并等待协调线程退出（幂等；Drop 也会调用）
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let tx = lock(&self.wake_tx).clone();
        if let Some(tx) = tx {
            let _ = tx.send(CoordEvent::Stop);
        }
        let handle = lock(&self.coordinator).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire) == 1
    }

    /// 就绪状态（app_index_state 命令）：warming 时前端提示「索引中」并轮询
    pub fn status(&self) -> IndexStatus {
        IndexStatus {
            state: if self.is_ready() { "ready" } else { "warming" },
            entries: rlock(&self.entries).len(),
        }
    }

    #[allow(dead_code)] // 单元测试构造入口（非 test 构建无消费者）
    fn new(roots: Vec<PathBuf>, cache: Option<PathBuf>, uwp: bool) -> Self {
        let idx = Self::base(roots, cache, uwp);
        let _ = idx.refresh();
        idx
    }

    /// 应用名 → 匹配形态：命中缓存直接克隆，未命中计算一次并写入
    fn forms_for(&self, name: &str) -> super::MatchForms {
        let mut cache = lock(&self.forms);
        if let Some(forms) = cache.get(name) {
            return forms.clone();
        }
        let forms = super::MatchForms::new(name);
        cache.insert(name.to_string(), forms.clone());
        #[cfg(test)]
        self.forms_computed.fetch_add(1, Ordering::Relaxed);
        forms
    }

    fn walk_start_roots(&self) -> Vec<RawEntry> {
        #[cfg(test)]
        self.counters.start_walks.fetch_add(1, Ordering::Relaxed);
        let mut raws = Vec::new();
        for root in &self.roots {
            walk_raw(root, 0, &mut raws);
        }
        raws
    }

    /// 全量刷新：开始菜单 + AppsFolder 都走一遍，但旧条目/图标/拼音复用；
    /// 返回 false = 上一次全量尚未完成，本次跳过
    pub fn refresh(&self) -> bool {
        self.refresh_core(false).is_some()
    }

    /// com_ready=true 表示当前线程已持有 ComScope（协调线程只初始化一次）
    fn refresh_core(&self, com_ready: bool) -> Option<RefreshOutcome> {
        if self.refreshing.swap(true, Ordering::SeqCst) {
            return None;
        }
        let at = Instant::now();
        let outcome = {
            let _guard = lock(&self.scan_lock);
            #[cfg(test)]
            self.counters.full_scans.fetch_add(1, Ordering::Relaxed);
            if let Some(dir) = &self.cache {
                let _ = fs::create_dir_all(dir);
            }
            let walk_at = Instant::now();
            let start_raws = self.walk_start_roots();
            let walk_ms = walk_at.elapsed();
            // COM 枚举单列：卡在 COM 时能一眼与目录遍历区分（#21/#23）
            let com_at = Instant::now();
            let uwp_raws = if self.uwp {
                if com_ready {
                    scan_uwp_descs_com()
                } else {
                    scan_uwp_descs_sync()
                }
            } else {
                Vec::new()
            };
            let com_ms = com_at.elapsed();

            let prev_start = rlock(&self.start_entries).clone();
            let prev_uwp = rlock(&self.uwp_entries).clone();
            let start_changed = raws_differ(&start_raws, &prev_start);
            let uwp_changed = raws_differ(&uwp_raws, &prev_uwp);
            let mut start_arc = prev_start.clone();
            let mut uwp_arc = prev_uwp.clone();
            let mut loaded_icons: HashMap<u64, String> = HashMap::new();
            if start_changed {
                let built = self.build_entries(start_raws, &prev_start);
                loaded_icons.extend(built.loaded_icons);
                start_arc = Arc::new(built.entries);
            }
            if uwp_changed {
                let built = self.build_entries(uwp_raws, &prev_uwp);
                loaded_icons.extend(built.loaded_icons);
                uwp_arc = Arc::new(built.entries);
            }
            let changed = start_changed || uwp_changed;
            #[cfg(test)]
            self.pause_if_configured();
            let entries_len;
            if changed {
                if start_changed {
                    *wlock(&self.start_entries) = start_arc.clone();
                }
                if uwp_changed {
                    *wlock(&self.uwp_entries) = uwp_arc.clone();
                }
                let merged = Arc::new(merge_entries(&start_arc, &uwp_arc));
                entries_len = merged.len();
                self.install_icons(&merged, loaded_icons);
                *wlock(&self.entries) = merged.clone();
                if let Some(dir) = &self.cache {
                    #[cfg(test)]
                    self.counters.prune_runs.fetch_add(1, Ordering::Relaxed);
                    Self::prune_cache(dir, &merged);
                }
            } else {
                entries_len = rlock(&self.entries).len();
            }
            super::diag::log_stage(
                "apps_scan",
                (walk_ms + com_ms).as_secs_f64() * 1000.0,
                &[
                    ("walk_ms", format!("{:.2}", walk_ms.as_secs_f64() * 1000.0)),
                    ("com_ms", format!("{:.2}", com_ms.as_secs_f64() * 1000.0)),
                    ("entries", entries_len.to_string()),
                ],
            );
            super::diag::log_stage(
                "apps_refresh",
                at.elapsed().as_secs_f64() * 1000.0,
                &[
                    ("entries", entries_len.to_string()),
                    ("changed", changed.to_string()),
                ],
            );
            RefreshOutcome
        };
        self.ready.store(1, Ordering::Release);
        self.refreshing.store(false, Ordering::SeqCst);
        Some(outcome)
    }

    /// 开始菜单增量对账（#23）：只重走开始菜单 .lnk 目录树（不碰 AppsFolder
    /// COM）；无差异时直接返回，不发布、不 prune、不触发回填。返回索引是否变化
    fn reconcile_start_menu(&self) -> bool {
        let at = Instant::now();
        let _guard = lock(&self.scan_lock);
        #[cfg(test)]
        self.counters.reconciles.fetch_add(1, Ordering::Relaxed);
        let raws = self.walk_start_roots();
        let prev = rlock(&self.start_entries).clone();
        if !raws_differ(&raws, &prev) {
            super::diag::log_stage(
                "apps_reconcile",
                at.elapsed().as_secs_f64() * 1000.0,
                &[
                    ("entries", prev.len().to_string()),
                    ("added", "0".into()),
                    ("removed", "0".into()),
                    ("changed", "0".into()),
                ],
            );
            return false;
        }
        let built = self.build_entries(raws, &prev);
        let added = built.added;
        let removed = built.removed;
        let changed = built.changed;
        let loaded_icons = built.loaded_icons;
        let start_arc = Arc::new(built.entries);
        let uwp_arc = rlock(&self.uwp_entries).clone();
        *wlock(&self.start_entries) = start_arc.clone();
        let merged = Arc::new(merge_entries(&start_arc, &uwp_arc));
        let entries_len = merged.len();
        self.install_icons(&merged, loaded_icons);
        *wlock(&self.entries) = merged.clone();
        if let Some(dir) = &self.cache {
            #[cfg(test)]
            self.counters.prune_runs.fetch_add(1, Ordering::Relaxed);
            Self::prune_cache(dir, &merged);
        }
        super::diag::log_stage(
            "apps_reconcile",
            at.elapsed().as_secs_f64() * 1000.0,
            &[
                ("entries", entries_len.to_string()),
                ("added", added.to_string()),
                ("removed", removed.to_string()),
                ("changed", changed.to_string()),
            ],
        );
        true
    }

    /// 按原始描述构建条目：同路径同图标键同名的旧条目直接复用（含拼音形态），
    /// 新增/变更条目按名查 forms 缓存；图标只从 icons 快照 + 磁盘缓存查一次
    fn build_entries(&self, raws: Vec<RawEntry>, prev: &[AppEntry]) -> Built {
        let prev_by_path: HashMap<&str, &AppEntry> =
            prev.iter().map(|e| (e.path.as_str(), e)).collect();
        let icon_present: HashSet<u64> = {
            let icons = rlock(&self.icons);
            let mut present = HashSet::new();
            for raw in &raws {
                if icons.contains_key(&raw.icon_key) {
                    present.insert(raw.icon_key);
                }
            }
            present
        };
        let mut loaded_icons: HashMap<u64, String> = HashMap::new();
        if let Some(dir) = &self.cache {
            for raw in &raws {
                if icon_present.contains(&raw.icon_key) || loaded_icons.contains_key(&raw.icon_key)
                {
                    continue;
                }
                let file = dir.join(format!("{:016x}.png", raw.icon_key));
                if let Ok(bytes) = fs::read(&file) {
                    loaded_icons.insert(raw.icon_key, to_data_url(&bytes));
                }
            }
        }
        let mut entries = Vec::with_capacity(raws.len());
        let mut matched = 0usize;
        let mut changed = 0usize;
        let mut added = 0usize;
        for raw in raws {
            if let Some(old) = prev_by_path.get(raw.path.as_str()) {
                matched += 1;
                if old.name == raw.name && old.icon_key == raw.icon_key {
                    entries.push((*old).clone());
                    continue;
                }
                changed += 1;
                let forms = if old.name == raw.name {
                    old.forms.clone()
                } else {
                    self.forms_for(&raw.name)
                };
                entries.push(AppEntry {
                    name: raw.name,
                    path: raw.path,
                    icon_key: raw.icon_key,
                    forms,
                });
            } else {
                added += 1;
                let forms = self.forms_for(&raw.name);
                entries.push(AppEntry {
                    name: raw.name,
                    path: raw.path,
                    icon_key: raw.icon_key,
                    forms,
                });
            }
        }
        let removed = prev.len().saturating_sub(matched);
        Built {
            entries,
            loaded_icons,
            added,
            removed,
            changed,
        }
    }

    /// 图标表发布：插入新从磁盘读到的图标，清掉不再属于任何条目的键
    fn install_icons(&self, merged: &[AppEntry], loaded_icons: HashMap<u64, String>) {
        let keep: HashSet<u64> = merged.iter().map(|e| e.icon_key).collect();
        let mut icons = wlock(&self.icons);
        for (key, url) in loaded_icons {
            if keep.contains(&key) {
                icons.insert(key, url);
            }
        }
        icons.retain(|key, _| keep.contains(key));
    }

    /// 后台补齐缺失图标（#23）：单飞 worker + dirty 补一轮；独立线程内只
    /// 初始化一次 COM，所有 COM 对象在提取函数内释放后再于线程退出时
    /// CoUninitialize。失败键写持久负缓存并指数退避，成功删除标记
    pub fn spawn_icon_backfill(self: &Arc<Self>) {
        self.request_icon_backfill();
    }

    fn request_icon_backfill(self: &Arc<Self>) {
        self.icon_dirty.store(true, Ordering::SeqCst);
        if self
            .icon_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let this = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("zap-app-icons".into())
            .spawn(move || this.icon_backfill_worker());
        if spawned.is_err() {
            self.icon_running.store(false, Ordering::SeqCst);
            super::diag::log_warn("app index\t图标回填线程启动失败");
        }
    }

    fn icon_backfill_worker(self: Arc<Self>) {
        // COM 每线程只初始化一次；Drop 发生在所有提取调用返回、对象释放之后
        let _com = ComScope::init();
        loop {
            self.icon_dirty.store(false, Ordering::SeqCst);
            self.icon_backfill_pass();
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            self.icon_running.store(false, Ordering::SeqCst);
            if self.icon_dirty.swap(false, Ordering::SeqCst)
                && self
                    .icon_running
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                continue;
            }
            break;
        }
        self.icon_running.store(false, Ordering::SeqCst);
    }

    fn icon_backfill_pass(&self) {
        let at = Instant::now();
        let entries = rlock(&self.entries).clone();
        let now = unix_ms();
        let (pending, skipped) = {
            let icons = rlock(&self.icons);
            let mut pending: Vec<(u64, String)> = Vec::new();
            let mut seen: HashSet<u64> = HashSet::new();
            let mut skipped = 0usize;
            for e in entries.iter() {
                if icons.contains_key(&e.icon_key) || !seen.insert(e.icon_key) {
                    continue;
                }
                let may_try = match &self.cache {
                    Some(dir) => can_try_icon_at(dir, e.icon_key, now),
                    None => true,
                };
                if !may_try {
                    skipped += 1;
                    continue;
                }
                pending.push((e.icon_key, e.path.clone()));
            }
            (pending, skipped)
        };
        let pending_n = pending.len();
        let mut fills: Vec<(u64, String)> = Vec::new();
        for (key, path) in pending {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            let png = if path.starts_with("shell:") {
                extract_uwp_icon_com_ready(&path)
            } else {
                extract_icon_png(&path)
            };
            match png {
                Some(png) => {
                    if let Some(dir) = &self.cache {
                        let _ = fs::write(dir.join(format!("{:016x}.png", key)), &png);
                        let _ = fs::remove_file(icon_fail_path(dir, key));
                    }
                    fills.push((key, to_data_url(&png)));
                }
                None => {
                    if let Some(dir) = &self.cache {
                        let _ = record_icon_failure_at(
                            dir,
                            key,
                            unix_ms(),
                            ICON_RETRY_BASE_MS,
                            ICON_RETRY_MAX_MS,
                        );
                    }
                }
            }
        }
        let filled_n = fills.len();
        if !fills.is_empty() {
            // 图标表短写锁插入；只接受当前索引仍引用的键（提取期间可能已卸载）
            let current = rlock(&self.entries).clone();
            let valid: HashSet<u64> = current.iter().map(|e| e.icon_key).collect();
            let mut icons = wlock(&self.icons);
            for (key, url) in fills {
                if valid.contains(&key) {
                    icons.entry(key).or_insert(url);
                }
            }
        }
        super::diag::log_stage(
            "icon_backfill",
            at.elapsed().as_secs_f64() * 1000.0,
            &[
                ("pending", pending_n.to_string()),
                ("filled", filled_n.to_string()),
                ("skipped", skipped.to_string()),
            ],
        );
    }

    /// 清掉已卸载应用遗留的图标缓存（.png）与孤儿失败标记（.fail）。
    /// 仅在索引实际变化后调用（#23），无变化对账/监听抖动不反复扫目录
    fn prune_cache(dir: &Path, entries: &[AppEntry]) {
        let keep: HashSet<String> = entries
            .iter()
            .map(|e| format!("{:016x}", e.icon_key))
            .collect();
        let Ok(rd) = fs::read_dir(dir) else { return };
        for f in rd.flatten() {
            let fname = f.file_name();
            let Some(name) = fname.to_str() else { continue };
            let stem = name
                .strip_suffix(".png")
                .or_else(|| name.strip_suffix(".fail"));
            let Some(stem) = stem else { continue };
            if !keep.contains(stem) {
                let _ = fs::remove_file(f.path());
            }
        }
    }

    /// 测试/观测用：全部条目数与其中带图标的条目数
    #[cfg(test)]
    pub(crate) fn stats(&self) -> (usize, usize) {
        let entries = rlock(&self.entries);
        let icons = rlock(&self.icons);
        (
            entries.len(),
            entries
                .iter()
                .filter(|e| icons.contains_key(&e.icon_key))
                .count(),
        )
    }

    #[cfg(test)]
    fn counts(&self) -> ScanCounts {
        ScanCounts {
            full_scans: self.counters.full_scans.load(Ordering::Relaxed),
            reconciles: self.counters.reconciles.load(Ordering::Relaxed),
            start_walks: self.counters.start_walks.load(Ordering::Relaxed),
            prune_runs: self.counters.prune_runs.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    fn forms_computed_count(&self) -> usize {
        self.forms_computed.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn set_publish_pause(&self, pause: Option<Arc<PublishPause>>) {
        *lock(&self.pause_before_publish) = pause;
    }

    #[cfg(test)]
    fn pause_if_configured(&self) {
        let pause = lock(&self.pause_before_publish).clone();
        if let Some(pause) = pause {
            pause.entered.wait();
            pause.release.wait();
        }
    }

    pub fn search(
        &self,
        query: &str,
        limit: usize,
        launches: &HashMap<String, i64>,
    ) -> Vec<SearchItem> {
        let entries = rlock(&self.entries).clone();
        let q = query.trim().to_lowercase();
        let mut scored: Vec<(f32, usize)> = Vec::new();

        for (i, e) in entries.iter().enumerate() {
            if let Some(s) = e.forms.score(&q) {
                // 名字越短权重略高；启动次数加权（同档内常用者靠前，+0.5×次数
                // 上限 15 分，跨得过同档微差、越不过前缀>包含的 20 分档差）
                let used = launches.get(&e.path).copied().unwrap_or(0);
                let boost = (used.min(30) as f32) * 0.5;
                scored.push((s + boost - e.name.chars().count() as f32 * 0.05, i));
            }
        }

        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(limit);

        let icons = rlock(&self.icons);
        scored
            .into_iter()
            .map(|(score, i)| {
                let e = &entries[i];
                SearchItem {
                    // id 由路径哈希派生：重扫/重启后同一条目 id 不变（固定/启动计数跨会话寻址）
                    id: format!("app:{:016x}", super::stable_key(&e.path)),
                    title: e.name.clone(),
                    subtitle: e.path.clone(),
                    kind: "app".into(),
                    target: e.path.clone(),
                    // 图标按需传输：条目只带键不带 base64，缺图条目维持 None 走角标
                    icon: None,
                    icon_key: icons
                        .contains_key(&e.icon_key)
                        .then(|| e.icon_key.to_string()),
                    pinned: false,
                    score,
                }
            })
            .collect()
    }

    /// 最常用应用条目（空面板呼出的「呼出 → Enter 即启动」路径）：只收真实
    /// 启动过的（launches>0），按启动次数降序、同数次序稳定（索引序）。
    /// 展示顺序即数组序，score 仅作标记
    pub fn top_launch_items(
        &self,
        launches: &HashMap<String, i64>,
        limit: usize,
    ) -> Vec<SearchItem> {
        let entries = rlock(&self.entries).clone();
        let mut scored: Vec<(i64, usize)> = entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                let n = launches.get(&e.path).copied().unwrap_or(0);
                (n > 0).then_some((n, i))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        scored.truncate(limit);
        let icons = rlock(&self.icons);
        scored
            .into_iter()
            .enumerate()
            .map(|(rank, (_, i))| {
                let e = &entries[i];
                SearchItem {
                    id: format!("app:{:016x}", super::stable_key(&e.path)),
                    title: e.name.clone(),
                    subtitle: e.path.clone(),
                    kind: "app".into(),
                    target: e.path.clone(),
                    // 同 search：图标按需传输，条目只带键
                    icon: None,
                    icon_key: icons
                        .contains_key(&e.icon_key)
                        .then(|| e.icon_key.to_string()),
                    pinned: false,
                    score: 55.0 - rank as f32,
                }
            })
            .collect()
    }

    /// 图标按需批量拉取（app_icons 命令后端）：键 = icon_key 十进制串。
    /// 只返回当前有图的键；缺图标键不返回——前端不缓存负值，后台
    /// 图标回填补齐后下次搜索/拉取自然可见
    pub fn icon_urls(&self, keys: &[u64]) -> std::collections::HashMap<u64, String> {
        let icons = rlock(&self.icons);
        keys.iter()
            .filter_map(|key| icons.get(key).map(|url| (*key, url.clone())))
            .collect()
    }
}

impl Drop for AppIndex {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 协调线程：启动监听 → 首扫（COM 线程内只初始化一次）→ 事件/调度循环 →
/// 退出时停止并 join 监听线程，最后释放 COM（ComScope drop）
fn run_coordinator(
    weak: Weak<AppIndex>,
    stop: Arc<AtomicBool>,
    tx: Sender<CoordEvent>,
    rx: Receiver<CoordEvent>,
    roots: Vec<PathBuf>,
    uwp: bool,
    unhealthy: Arc<AtomicUsize>,
) {
    let mut watchers = Vec::new();
    for root in roots {
        let tx_watch = tx.clone();
        let stop_watch = stop.clone();
        let unhealthy_watch = unhealthy.clone();
        let spawned = std::thread::Builder::new()
            .name("zap-app-watch".into())
            .spawn(move || {
                super::appwatch::watch_root(
                    root,
                    stop_watch,
                    unhealthy_watch,
                    WATCH_RETRY,
                    WATCH_WAIT_TIMEOUT,
                    move || {
                        let _ = tx_watch.send(CoordEvent::WatchChanged);
                    },
                );
            });
        match spawned {
            Ok(handle) => watchers.push(handle),
            Err(e) => {
                // 监听线程起不来等同该根目录监听永久不健康：退化到低频兜底
                unhealthy.fetch_add(1, Ordering::SeqCst);
                super::diag::log_warn(&format!("appwatch\t监听线程启动失败：{e}"));
            }
        }
    }

    // COM 仅在本协调线程初始化一次；所有 COM 对象在扫描函数内释放，
    // 本作用域在函数末尾（监听 join 之后、不再有 COM 调用）才 CoUninitialize
    let _com = if uwp { Some(ComScope::init()) } else { None };

    let t0 = Instant::now();
    let initial = match weak.upgrade() {
        Some(this) => {
            let outcome = this.refresh_core(true);
            if outcome.is_some() {
                super::diag::log(&format!("index\t首扫耗时 {}ms", t0.elapsed().as_millis()));
                if !stop.load(Ordering::SeqCst) {
                    this.request_icon_backfill();
                }
            }
            true
        }
        None => false,
    };
    if !initial {
        stop.store(true, Ordering::SeqCst);
        for handle in watchers {
            let _ = handle.join();
        }
        return;
    }

    let mut scheduler = Scheduler::new(Instant::now());
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let now = Instant::now();
        let watcher_unhealthy = unhealthy.load(Ordering::SeqCst) > 0;
        if let Some(action) = scheduler.take_action(now, watcher_unhealthy) {
            let Some(this) = weak.upgrade() else { break };
            match action {
                CoordAction::FullRefresh => {
                    if this.refresh_core(true).is_some() && !stop.load(Ordering::SeqCst) {
                        this.request_icon_backfill();
                    }
                }
                CoordAction::Reconcile => {
                    if this.reconcile_start_menu() && !stop.load(Ordering::SeqCst) {
                        this.request_icon_backfill();
                    }
                }
            }
            continue;
        }
        let wait = scheduler.next_wait(now, watcher_unhealthy);
        match rx.recv_timeout(wait) {
            Ok(CoordEvent::WatchChanged) => scheduler.on_watch_event(Instant::now()),
            Ok(CoordEvent::Stop) => break,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    stop.store(true, Ordering::SeqCst);
    for handle in watchers {
        let _ = handle.join();
    }
}

fn raws_differ(raws: &[RawEntry], prev: &[AppEntry]) -> bool {
    raws.len() != prev.len()
        || raws
            .iter()
            .zip(prev)
            .any(|(r, e)| r.path != e.path || r.name != e.name || r.icon_key != e.icon_key)
}

fn merge_entries(start: &[AppEntry], uwp: &[AppEntry]) -> Vec<AppEntry> {
    let mut out = Vec::with_capacity(start.len() + uwp.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(start.len() + uwp.len());
    for e in start {
        seen.insert(e.name.to_lowercase());
        out.push(e.clone());
    }
    for e in uwp {
        if seen.insert(e.name.to_lowercase()) {
            out.push(e.clone());
        }
    }
    out
}

/// 失败负缓存文件路径：与 `<key>.png` 同目录，prune 按 stem 对齐清理
fn icon_fail_path(dir: &Path, key: u64) -> PathBuf {
    dir.join(format!("{:016x}.fail", key))
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// 读失败标记：返回 (尝试次数, 下次允许尝试的 unix 毫秒)
fn read_icon_failure(dir: &Path, key: u64) -> Option<(u32, u64)> {
    let text = fs::read_to_string(icon_fail_path(dir, key)).ok()?;
    let mut parts = text.split_whitespace();
    let attempts: u32 = parts.next()?.parse().ok()?;
    let next_ms: u64 = parts.next()?.parse().ok()?;
    Some((attempts, next_ms))
}

/// 指数退避：第 n 次失败后等待 base × 2^(n-1)，封顶 max
fn icon_retry_delay(attempts: u32, base_ms: u64, max_ms: u64) -> u64 {
    let exp = attempts.saturating_sub(1).min(20);
    base_ms.saturating_mul(1u64 << exp).min(max_ms)
}

/// 指定时刻是否允许尝试提取：无标记=允许；未到 next_retry=跳过
fn can_try_icon_at(dir: &Path, key: u64, now_ms: u64) -> bool {
    match read_icon_failure(dir, key) {
        Some((_, next_ms)) => now_ms >= next_ms,
        None => true,
    }
}

/// 记录一次失败并推进退避（attempts 递增、计算下次重试时刻），返回下次时刻
fn record_icon_failure_at(dir: &Path, key: u64, now_ms: u64, base_ms: u64, max_ms: u64) -> u64 {
    let attempts = read_icon_failure(dir, key)
        .map(|(a, _)| a.saturating_add(1))
        .unwrap_or(1);
    let next_ms = now_ms.saturating_add(icon_retry_delay(attempts, base_ms, max_ms));
    let _ = fs::write(icon_fail_path(dir, key), format!("{attempts} {next_ms}\n"));
    next_ms
}

// ---------- 启动统计（frecency）----------

pub fn init_stats(conn: &Connection) {
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_stats (
             target TEXT PRIMARY KEY,
             launches INTEGER NOT NULL DEFAULT 0,
             last_at INTEGER NOT NULL DEFAULT 0
         );",
    );
}

/// open_item 记一次启动：按 target（lnk 路径 / shell:AppsFolder AUMID）计数
pub fn record_launch(conn: &Connection, target: &str) {
    let _ = conn.execute(
        "INSERT INTO app_stats(target, launches, last_at) VALUES(?1, 1, ?2)
         ON CONFLICT(target) DO UPDATE SET launches=launches+1, last_at=excluded.last_at",
        params![target, now_ms()],
    );
}

/// 全量加载启动计数（表里只有真实启动过的应用，通常几十行）
pub(crate) fn load_launch_counts(conn: &Connection) -> HashMap<String, i64> {
    // prepare_cached（审计 G1）：空面板呼出每次走这里
    let Ok(mut stmt) = conn.prepare_cached("SELECT target, launches FROM app_stats") else {
        return HashMap::new();
    };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) else {
        return HashMap::new();
    };
    rows.flatten().collect()
}

/// 卸载器快捷方式（"卸载XX" / "Uninstall…"）：误触即启动卸载程序，不作应用收录
fn is_uninstaller(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("卸载") || n.contains("uninst")
}

/// 开始菜单 .lnk 原始遍历：语义与旧 walk 一致（深度≤4、仅 .lnk、跳过卸载器、
/// read_dir 顺序），只产出可比较描述；图标/拼音构建延后到对账阶段
fn walk_raw(dir: &Path, depth: u8, out: &mut Vec<RawEntry>) {
    if depth > 4 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            walk_raw(&p, depth + 1, out);
        } else if p.extension().is_some_and(|ext| ext == "lnk") {
            let Some(stem) = p.file_stem() else { continue };
            let name = stem.to_string_lossy().to_string();
            if is_uninstaller(&name) {
                continue;
            }
            let path = p.to_string_lossy().to_string();
            let icon_key = cache_key(&path);
            out.push(RawEntry {
                name,
                path,
                icon_key,
            });
        }
    }
}

/// FNV-1a(路径 + lnk mtime)：mtime 入键，应用更新后图标缓存自动失效
fn cache_key(lnk: &str) -> u64 {
    fn feed(h: &mut u64, bytes: &[u8]) {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x100000001b3);
        }
    }
    let mut h = super::stable_key(lnk);
    if let Ok(d) = fs::metadata(lnk)
        .and_then(|md| md.modified())
        .map(|t| t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default())
    {
        feed(&mut h, &d.as_secs().to_le_bytes());
        feed(&mut h, &d.subsec_nanos().to_le_bytes());
    }
    h
}

/// 单次同步调用（测试/手动 refresh）：自建 COM 作用域，枚举函数返回（对象
/// 已释放）后再 CoUninitialize
fn scan_uwp_descs_sync() -> Vec<RawEntry> {
    let _com = ComScope::init();
    scan_uwp_descs_com()
}

/// AppsFolder COM 枚举（假定线程已初始化 COM）。COM 对象都是本函数局部量，
/// 错误早退/正常返回都会在返回调用方前释放；此处绝不调用 CoUninitialize
fn scan_uwp_descs_com() -> Vec<RawEntry> {
    use windows::Win32::System::Com::{CoTaskMemFree, IBindCtx};
    use windows::Win32::UI::Shell::{
        BHID_EnumItems, IEnumShellItems, IShellItem, SHCreateItemFromParsingName,
        SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_NORMALDISPLAY,
    };
    use windows::core::PCWSTR;

    /// GetDisplayName 返回的 PWSTR → String 并释放 COM 内存
    fn pw_take(pw: windows::core::PWSTR) -> String {
        unsafe {
            let mut len = 0usize;
            while *pw.as_ptr().add(len) != 0 {
                len += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(pw.as_ptr(), len));
            CoTaskMemFree(Some(pw.as_ptr().cast()));
            s
        }
    }

    let mut out = Vec::new();
    unsafe {
        let path = wide("shell:AppsFolder");
        let folder = match SHCreateItemFromParsingName::<_, Option<&IBindCtx>, IShellItem>(
            PCWSTR(path.as_ptr()),
            None,
        ) {
            Ok(folder) => folder,
            Err(_) => {
                super::diag::log_warn("shell:AppsFolder 打开失败，UWP 应用未收录");
                return out;
            }
        };
        let items = match folder
            .BindToHandler::<Option<&IBindCtx>, IEnumShellItems>(None, &BHID_EnumItems)
        {
            Ok(items) => items,
            Err(_) => {
                super::diag::log_warn("shell:AppsFolder 枚举失败");
                return out;
            }
        };

        let mut seen: HashSet<String> = HashSet::new();
        let mut arr: [Option<IShellItem>; 8] = std::array::from_fn(|_| None);
        loop {
            let mut fetched = 0u32;
            let _ = items.Next(&mut arr, Some(&mut fetched));
            if fetched == 0 {
                break;
            }
            for it in arr.iter_mut().take(fetched as usize) {
                let Some(it) = it.take() else { continue };
                let Ok(title) = it.GetDisplayName(SIGDN_NORMALDISPLAY) else {
                    continue;
                };
                let title = pw_take(title);
                let Ok(aumid) = it.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING) else {
                    continue;
                };
                let aumid = pw_take(aumid);
                // AppsFolder 是所有已注册应用的权威枚举：UWP/商店包（AUMID
                // 带 !）与仅在 AppsFolder 注册、无开始菜单 .lnk 的经典程序
                // （如 Docker Desktop，AUMID 为 Docker.DockerForWindows.Settings）
                // 一并收录；同名开始菜单条目由 merge_entries 去重，卸载器跳过。
                if is_uninstaller(&title) {
                    continue;
                }
                if !seen.insert(title.to_lowercase()) {
                    continue;
                }
                let target = format!("shell:AppsFolder\\{aumid}");
                let icon_key = cache_key(&target);
                out.push(RawEntry {
                    name: title,
                    path: target,
                    icon_key,
                });
            }
        }
    }
    out
}

pub struct AppsPlugin {
    pub index: std::sync::Arc<AppIndex>,
}

impl super::plugin::Plugin for AppsPlugin {
    fn id(&self) -> &'static str {
        "apps"
    }
    /// 启动统计的读取走 clip 连接（表小、全量快），needs_conn = true
    fn needs_conn(&self) -> bool {
        true
    }
    fn search(&self, query: &str, conn: Option<&Connection>) -> Vec<SearchItem> {
        let launches = conn.map(load_launch_counts).unwrap_or_default();
        self.index.search(query, 8, &launches)
    }
}

#[cfg(test)]
mod tests;
