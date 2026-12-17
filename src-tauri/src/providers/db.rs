//! 共享库的打开/迁移/坏库自愈（自 clipboard.rs 拆出，审计 D1）：open_db 是
//! 全库唯一连接工厂——clipboard_history 建表 + 五张业务表 init + schema 迁移
//! 全部收拢在此（原散落两处：engine 装配调 vault/appconfig/apps/stage 四个
//! init，clipimage 的 init 藏在 clipboard::open_db 内部）。打开即完整 schema，
//! 引擎/监听/图片 worker 三路连接口径一致
//!
//! #26-A 的三处治理：
//! - **quick_check 降频**：全库结构校验按「上次是否干净退出 + 距上次校验
//!   多久」决定要不要做。进程内三个连接只查一次；跨进程靠 clean_exit 标记，
//!   崩溃/断电后必查（那正是坏库最容易出现的时候）
//! - **写冲突可观测**：`database is locked` 计数进诊断，写路径带退避重试
//! - **空间可回收**：新库开 `auto_vacuum=INCREMENTAL`，配合后台增量回收，
//!   库文件不再随长期使用无界增长

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use rusqlite::Connection;

use super::util::now_ms;

/// 共享连接（UI 侧）的 busy_timeout：写冲突时最多等 1.5s 快速失败
const BUSY_TIMEOUT_UI_MS: i64 = 1500;
/// 后台写连接（监听 / 图片 worker）的 busy_timeout：后台线程等得起，
/// 宁可多等一会儿也别把剪贴板条目丢掉（#26 现场：4 次 database is locked）
const BUSY_TIMEOUT_WRITER_MS: i64 = 5000;

/// 写冲突累计次数（进诊断）：任何一次 SQLITE_BUSY/LOCKED 都计
static LOCK_ERRORS: AtomicU64 = AtomicU64::new(0);

/// 最近一次写库时间（Unix 毫秒）：write_retry 成功后更新。
/// 供后台维护线程判断「当前空闲」——整库 VACUUM 会独占写锁，
/// 不该在用户正忙着复制粘贴时把它塞进去
static LAST_WRITE_MS: AtomicU64 = AtomicU64::new(0);

/// 最近一次写库时间（Unix 毫秒；0 = 本次进程还没写过）
pub fn last_write_ms() -> u64 {
    LAST_WRITE_MS.load(Ordering::Relaxed)
}

/// 写冲突累计次数（诊断读）
pub fn lock_error_count() -> u64 {
    LOCK_ERRORS.load(Ordering::Relaxed)
}

/// 是否写冲突（SQLITE_BUSY / SQLITE_LOCKED）
pub fn is_busy(e: &rusqlite::Error) -> bool {
    match e {
        rusqlite::Error::SqliteFailure(err, _) => {
            err.code == rusqlite::ErrorCode::DatabaseBusy
                || err.code == rusqlite::ErrorCode::DatabaseLocked
        }
        _ => false,
    }
}

/// 写操作退避重试：写冲突时按 20/60/150ms 递增退避再试。
/// 只给后台写路径用（监听入库、图片入库）——UI 侧共享连接宁可快速失败，
/// 让用户重试，也不愿让一个命令把搜索排队（#25 锁纪律）。
/// 每次冲突都计入诊断计数
pub fn write_retry<T>(mut op: impl FnMut() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    const BACKOFF_MS: [u64; 4] = [0, 20, 60, 150];
    let mut last: Option<rusqlite::Error> = None;
    for ms in BACKOFF_MS {
        if ms > 0 {
            std::thread::sleep(Duration::from_millis(ms));
        }
        match op() {
            Ok(v) => {
                // 记下最近写库时刻：后台维护据此判断是否空闲（整库 VACUUM
                // 独占写锁，不能撞上用户正在录入）
                LAST_WRITE_MS.store(now_ms() as u64, Ordering::Relaxed);
                return Ok(v);
            }
            Err(e) => {
                if !is_busy(&e) {
                    return Err(e);
                }
                LOCK_ERRORS.fetch_add(1, Ordering::Relaxed);
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| {
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None)
    }))
}

/// 健康检查的跨进程标记键（存 app_settings）
const KEY_CLEAN_EXIT: &str = "db_clean_exit";
const KEY_CHECKED_MS: &str = "db_checked_ms";
const KEY_CHECKED_BYTES: &str = "db_checked_bytes";
/// 两次全库 quick_check 的最小间隔：24h 内且上次干净退出 → 跳过
const HEALTH_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// 进程内健康决策标记：本进程是否已做过全库校验决策。
/// 三个连接（引擎/监听/图片 worker）只查一次：此前每次开连接都全库扫，
/// 172MB 库在机械盘上是秒级开销。
///
/// 用 AtomicBool 而非 Mutex：只有一个 bool，置位后只读——竞态最多让两个
/// 连接各查一次（都只是多扫一遍，不会出错）
static HEALTH_DECIDED: AtomicBool = AtomicBool::new(false);

/// 进程正在退出：退出后不再把「运行中」标记写回去
/// （否则退出标记可能被后到的连接开启动作改回 0，下次启动白做一次全库校验）
static EXITING: AtomicBool = AtomicBool::new(false);

/// 打开连接（UI 口径：busy_timeout 1.5s）
pub fn open_db(path: &Path) -> Result<Connection, String> {
    open_db_with(path, BUSY_TIMEOUT_UI_MS)
}

/// 打开连接（后台写口径：busy_timeout 5s）。监听与图片 worker 用这个——
/// 它们是后台线程，等得起，且丢一条剪贴板比多等 3 秒更糟
pub fn open_db_writer(path: &Path) -> Result<Connection, String> {
    open_db_with(path, BUSY_TIMEOUT_WRITER_MS)
}

fn open_db_with(path: &Path, busy_timeout_ms: i64) -> Result<Connection, String> {
    // 新库（文件不存在或为空）开 auto_vacuum=INCREMENTAL：删行释放的页会被
    // 增量回收，库文件不再只增不减。必须在建表之前设置才生效；
    // 存量库转换需要一次 VACUUM，交给后台维护线程做（见 maintenance.rs）
    let fresh = !path.exists()
        || std::fs::metadata(path)
            .map(|m| m.len() == 0)
            .unwrap_or(true);
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    if fresh {
        // 必须在任何写动作（含 journal_mode=WAL 的头改写）之前设置，
        // 否则 auto_vacuum 模式来不及写进库头就固化了
        let _ = conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;");
    }
    conn.execute_batch(&format!(
        // busy_timeout 显式化（评审 P1-07）：rusqlite 默认已是 5000ms，但那是
        // 隐式依赖——显式设 {busy_timeout_ms}ms 把「写-写冲突时最多等」变成明文
        // 契约。放在 journal_mode 之前，让 WAL 设置本身也受保护。
        // synchronous=NORMAL 是 WAL 模式推荐值（评审 P1-08）：fsync 只在
        // checkpoint 时发生，断电最多丢最后事务、库不损坏
        "PRAGMA busy_timeout={busy_timeout_ms};
         PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;"
    ))
    .map_err(|e| e.to_string())?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS clipboard_history (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             content TEXT NOT NULL UNIQUE,
             created_at INTEGER NOT NULL
         );",
    )
    .map_err(|e| e.to_string())?;
    init_all(&conn);
    // 迁移失败不再静默继续（2026-11-04 P1）：schema 停在旧版会让下游查询
    // 静默空返回（历史凭空消失零提示）。向上传播让 open_db_resilient 走
    // 坏库隔离重建，空库可自救，重建再失败才把错误摆到用户面前
    migrate(&conn)?;
    Ok(conn)
}

/// 五张业务表建表收拢（审计 D1）：全部 IF NOT EXISTS 幂等，监听/worker 连接
/// 打开时顺带保证表齐——谁先启动都不缺表
fn init_all(conn: &Connection) {
    super::appconfig::init_table(conn);
    super::apps::init_stats(conn);
    super::clipimage::init_table(conn);
    super::stage::init_table(conn);
    super::vault::init_table(conn);
}

/// 当前 schema 版本：每次破坏性/加列演进 +1，对应 migrate 里的 `v < N` 步骤
const SCHEMA_VERSION: i64 = 3;

/// schema 迁移器（评审 P1-14）：PRAGMA user_version 单向递增，BEGIN IMMEDIATE
/// 内重读版本 → 按 `v < N` 逐步执行 → 写回 → commit。三个连接（engine/监听/
/// 图片 worker）并发调用天然幂等——后到者在事务内看到已升级的版本号直接
/// 跳过。旧版「吞错 ALTER」收编为步骤 1：新库建表已走同款 ALTER（列已存在
/// 时该语句失败但事务内语句失败只回滚自身，版本照常写回）
fn migrate(conn: &Connection) -> Result<(), String> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| e.to_string())?;
    let result = (|| -> Result<(), String> {
        let v: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if v < 1 {
            // 步骤 1（v0→v1）：历史行固定标记列。已存在时失败可忽略（同旧版语义）
            let _ = conn.execute_batch(
                "ALTER TABLE clipboard_history ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
            );
        }
        if v < 2 {
            // 步骤 2（v1→v2，评审 P1-08）：head/nl_count 物化列。搜索评分的
            // substr 与换行数原来每击键对 top-300 全文现算（replace 全文扫描，
            // 把 clip 锁持有时长转嫁为主线程排队）；入库时写一次、读取改读列。
            // 回填对存量数据一次完成
            conn.execute_batch(
                "ALTER TABLE clipboard_history ADD COLUMN head TEXT NOT NULL DEFAULT '';
                 ALTER TABLE clipboard_history ADD COLUMN nl_count INTEGER NOT NULL DEFAULT 0;
                 UPDATE clipboard_history SET
                     head = substr(content, 1, 256),
                     nl_count = length(content) - length(replace(content, char(10), ''));",
            )
            .map_err(|e| format!("物化列迁移失败: {e}"))?;
        }
        if v < 3 {
            // 步骤 3（v2→v3，#26-A）：图片全图字节外置到内容寻址文件仓库，
            // 库里只留 hash/size/缩略图/相对路径。path 为空 = 字节仍在 BLOB
            // 列（迁移未完成或回退模式），读路径两种都认——列加了就不怕半新半旧
            // 新库建表已含该列（clipimage::init_table），ALTER 会因重复列失败，
            // 失败可忽略（同旧版语义）
            let _ = conn.execute_batch(
                "ALTER TABLE clipboard_images ADD COLUMN path TEXT NOT NULL DEFAULT ''",
            );
        }
        conn.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION}"))
            .map_err(|e| e.to_string())?;
        Ok(())
    })();
    match result {
        Ok(()) => conn.execute_batch("COMMIT").map_err(|e| e.to_string()),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// 带损坏自愈的打开（评审 P0-1②）：open 成功还要过 quick_check——页头有效
/// 但页损坏时建表可能侥幸通过，首查才炸，把「能打开」当「健康」会留下更深的
/// 静默故障。判定失败则关闭连接后把库连同 -wal/-shm 三件套隔离改名
/// （zap.db.broken-<ts>[…]），现场保留供诊断，重建空库继续启动。
/// SearchEngine::new 与两个监听线程都走这里：主路径自愈后，后启动的
/// watcher 打开的已是新库。重建再失败只能是磁盘/权限级故障，向上传错误。
pub fn open_db_resilient(path: &Path) -> Result<Connection, String> {
    resilient_with(path, false)
}

/// 带损坏自愈的打开（后台写口径：busy_timeout 5s）
pub fn open_db_resilient_writer(path: &Path) -> Result<Connection, String> {
    resilient_with(path, true)
}

fn resilient_with(path: &Path, writer: bool) -> Result<Connection, String> {
    match try_open_checked(path, writer) {
        Ok(conn) => Ok(conn),
        Err(why) => {
            super::diag::log(&format!(
                "db\t库不健康，隔离重建\t{why}\t{}",
                path.display()
            ));
            quarantine_db(path);
            let reopened = if writer {
                open_db_writer(path)
            } else {
                open_db(path)
            };
            reopened.map_err(|e| {
                super::diag::log(&format!("db\t隔离后重建仍失败\t{e}\t{}", path.display()));
                format!("隔离重建仍失败: {e}（原始问题: {why}）")
            })
        }
    }
}

/// 是否需要做全库 quick_check（#26-A 降频核心）。
///
/// 判据三条同时成立才跳过：
/// 1. 进程内还没做过决策（三个连接只查一次）
/// 2. 上次进程是干净退出的（崩溃/断电后必查——坏库正是在那时产生）
/// 3. 距上次校验不到 24h，且库文件没有变小（变小 = 文件被外部换过）
///
/// 纯函数式判据（便于单测锁定语义）：传标记值返回是否要查
pub fn health_check_needed(
    clean_exit: bool,
    checked_ms: i64,
    checked_bytes: u64,
    now_ms: i64,
    size: u64,
) -> bool {
    if !clean_exit {
        return true;
    }
    if checked_ms <= 0 || now_ms.saturating_sub(checked_ms) >= HEALTH_TTL_MS {
        return true;
    }
    // 库文件变小 = 被外部替换/截断过，之前那次校验不再代表当前文件
    size < checked_bytes
}

fn try_open_checked(path: &Path, writer: bool) -> Result<Connection, String> {
    let conn = if writer {
        open_db_writer(path)
    } else {
        open_db(path)
    }?;
    // 决策一次（进程内共享）：三个连接各查一次 = 三遍全库扫描，
    // 172MB 库在机械盘上是秒级开销
    if HEALTH_DECIDED.swap(true, Ordering::Relaxed) {
        mark_running(&conn);
        return Ok(conn);
    }
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let clean_exit = super::appconfig::get(&conn, KEY_CLEAN_EXIT).as_deref() == Some("1");
    let checked_ms = super::appconfig::get(&conn, KEY_CHECKED_MS)
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let checked_bytes = super::appconfig::get(&conn, KEY_CHECKED_BYTES)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    if !health_check_needed(clean_exit, checked_ms, checked_bytes, now_ms(), size) {
        // 跳过全库校验：本次仍是「运行中」标记（clean_exit=0），
        // 下次干净退出后再置 1
        mark_running(&conn);
        return Ok(conn);
    }
    // quick_check 轻量校验（B-tree 结构级，不读全量数据）；非 "ok" 一律按坏库处理
    match conn.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0)) {
        Ok(s) if s == "ok" => {
            let _ = super::appconfig::set(&conn, KEY_CHECKED_MS, &now_ms().to_string());
            let _ = super::appconfig::set(&conn, KEY_CHECKED_BYTES, &size.to_string());
            mark_running(&conn);
            Ok(conn)
        }
        Ok(s) => Err(format!("quick_check: {s}")),
        Err(e) => Err(format!("quick_check 执行失败: {e}")),
    }
}

/// 标记「本次进程运行中」（干净退出标记置 0）。标记写失败不影响启动。
/// 已是 0 时不重写——维护线程每轮都会开连接，无谓的写事务没有意义。
/// 进程正在退出时跳过：退出路径刚写下的「干净退出」不能被这里改回去
fn mark_running(conn: &Connection) {
    if EXITING.load(Ordering::Relaxed) {
        return;
    }
    if super::appconfig::get(conn, KEY_CLEAN_EXIT).as_deref() != Some("0") {
        let _ = super::appconfig::set(conn, KEY_CLEAN_EXIT, "0");
    }
}

/// 标记「本次进程干净退出」（下次启动可据此决定要不要全库校验）。
/// 由退出路径调用；写失败只是让下次多做一次校验，无副作用
pub fn mark_clean_exit(conn: &Connection) {
    EXITING.store(true, Ordering::Relaxed);
    let _ = super::appconfig::set(conn, KEY_CLEAN_EXIT, "1");
}

/// 坏库三件套改名隔离。Windows 下文件被占用时改名失败，尽力而为逐个处理：
/// 主文件改不动时 -wal/-shm 大概率同样改不动，重建 open 会原样报错给上层。
fn quarantine_db(path: &Path) {
    let ts = now_ms();
    for suffix in ["", "-wal", "-shm"] {
        let mut src = std::ffi::OsString::from(path.as_os_str());
        src.push(suffix);
        let src = PathBuf::from(src);
        if !src.exists() {
            continue;
        }
        let mut dst = std::ffi::OsString::from(path.as_os_str());
        dst.push(format!(".broken-{ts}{suffix}"));
        match std::fs::rename(&src, PathBuf::from(dst)) {
            Ok(()) => super::diag::log(&format!("db\t已隔离\t{}\t{}", src.display(), suffix)),
            Err(e) => {
                super::diag::log(&format!("db\t隔离失败\t{}\t{e}", src.display()));
                // 主文件改不动就别留半套现场：伴生文件留在原地与新库同名会
                // 被 SQLite 当成恢复源——能删则删
                if !suffix.is_empty() {
                    let _ = std::fs::remove_file(&src);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用临时目录：先清掉同 PID 的历史残留，再重建。
    /// 只在测试末尾清理不够——断言失败或进程被中断会提前退出并留下脏库，
    /// 下次 Windows 复用同一 PID 时 `CREATE TABLE` 撞上旧表而失败，形成
    /// 「失败留脏 → 撞脏再失败」的自增强循环（2026-11-06 pre-push 实证）。
    fn fresh_dir(prefix: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn 临时目录每次都干净_不继承历史残留() {
        let dir = fresh_dir("zap-freshdir-test");
        std::fs::write(dir.join("stale.db"), b"stale").unwrap();
        let again = fresh_dir("zap-freshdir-test");
        assert_eq!(dir, again);
        assert!(!again.join("stale.db").exists(), "历史残留必须被清掉");
        let _ = std::fs::remove_dir_all(&again);
    }

    #[test]
    fn 坏库隔离重建_好库原样通过() {
        let dir = fresh_dir("zap-dbtest");
        let db = dir.join("zap.db");

        // 好库：写入后 resilient 重开，数据原样、不产生 broken 文件
        {
            let conn = open_db(&db).unwrap();
            conn.execute(
                "INSERT INTO clipboard_history(content, created_at) VALUES('存活样本', 1)",
                [],
            )
            .unwrap();
        }
        let conn = open_db_resilient(&db).expect("好库应直通");
        let n: i64 = conn
            .query_row("SELECT count(*) FROM clipboard_history", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "好库数据不受自愈路径影响");
        drop(conn);
        let broken: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".broken-"))
            .collect();
        assert!(broken.is_empty(), "好库不得触发隔离");

        // 坏库：非 SQLite 字节 → open 失败 → 隔离改名 + 空库重建
        std::fs::write(&db, b"this is definitely not a sqlite database").unwrap();
        let conn = open_db_resilient(&db).expect("坏库应被隔离并重建空库");
        let n: i64 = conn
            .query_row("SELECT count(*) FROM clipboard_history", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "重建后是空库");
        drop(conn);
        let broken: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("zap.db.broken-"))
            .collect();
        assert_eq!(broken.len(), 1, "坏库现场应保留一份 {broken:?}");
        let kept = std::fs::read(dir.join(&broken[0])).unwrap();
        assert_eq!(
            kept, b"this is definitely not a sqlite database",
            "现场字节原样"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 新库开增量回收模式（#26-A）：删行释放的页会被回收，库文件不再只增不减。
    /// 存量库要转换得跑 VACUUM（后台维护线程做）
    #[test]
    fn 新库开增量回收模式() {
        let dir = fresh_dir("zap-avtest");
        let db = dir.join("zap.db");
        let conn = open_db(&db).expect("建库");
        let mode: i64 = conn
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, 2, "新库应为 INCREMENTAL（2）");
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #26-A：quick_check 降频判据。崩溃后必查、干净退出且 24h 内可跳过、
    /// 库文件变小（被换过）必查
    #[test]
    fn 健康检查降频判据() {
        let now = 1_000_000_000i64;
        // 干净退出 + 刚查过 + 文件没变小 → 跳过
        assert!(!health_check_needed(true, now - 1000, 1000, now, 1000));
        // 上次不是干净退出（崩溃/断电）→ 必查
        assert!(health_check_needed(false, now - 1000, 1000, now, 1000));
        // 距上次校验超过 24h → 必查
        assert!(health_check_needed(
            true,
            now - HEALTH_TTL_MS - 1,
            1000,
            now,
            1000
        ));
        // 从没查过（checked_ms=0）→ 必查
        assert!(health_check_needed(true, 0, 1000, now, 1000));
        // 库文件变小（被外部替换/截断）→ 必查
        assert!(health_check_needed(true, now - 1000, 5000, now, 1000));
    }

    /// #26-A：写冲突退避重试——前两次 BUSY、第三次成功；冲突计入诊断计数
    #[test]
    fn 写冲突退避重试() {
        let mut attempts = 0;
        let before = lock_error_count();
        let r = write_retry(|| {
            attempts += 1;
            if attempts < 3 {
                Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    None,
                ))
            } else {
                Ok(42)
            }
        });
        assert_eq!(r.unwrap(), 42);
        assert_eq!(attempts, 3, "第三次才成功");
        assert!(lock_error_count() >= before + 2, "冲突次数应计入诊断");
    }

    /// 非写冲突错误不重试（原样上抛）
    #[test]
    fn 非冲突错误不重试() {
        let mut attempts = 0;
        let r: rusqlite::Result<()> = write_retry(|| {
            attempts += 1;
            Err(rusqlite::Error::InvalidQuery)
        });
        assert!(r.is_err());
        assert_eq!(attempts, 1, "非 BUSY 错误不该重试");
    }

    /// schema v3：图片表带 path 列（外置相对路径），新库与旧库升级后一致
    #[test]
    fn 图片表带外置路径列() {
        let dir = fresh_dir("zap-v3test");
        let db = dir.join("zap.db");
        // 造 v2 旧库：图片表无 path 列
        {
            let raw = rusqlite::Connection::open(&db).unwrap();
            raw.execute_batch(
                "CREATE TABLE clipboard_images (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     sha256 TEXT NOT NULL UNIQUE,
                     width INTEGER NOT NULL, height INTEGER NOT NULL,
                     size INTEGER NOT NULL, data BLOB NOT NULL, thumb BLOB NOT NULL,
                     created_at INTEGER NOT NULL, pinned INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO clipboard_images(sha256,width,height,size,data,thumb,created_at)
                     VALUES('h',1,1,1,X'00',X'00',1);
                 PRAGMA user_version=2;",
            )
            .unwrap();
        }
        let conn = open_db(&db).expect("v2 旧库应平滑升级");
        let path: String = conn
            .query_row(
                "SELECT path FROM clipboard_images WHERE sha256='h'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(path, "", "旧行未迁移前 path 为空（字节仍在 BLOB）");
        let cols: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('clipboard_images') WHERE name='path'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cols, 1, "path 列必须存在");
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 迁移器补列幂等() {
        let dir = fresh_dir("zap-migtest");
        let db = dir.join("zap.db");
        // 造 v0 旧库：无 pinned 列、user_version=0、有存量数据
        {
            let raw = rusqlite::Connection::open(&db).unwrap();
            raw.execute_batch(
                "CREATE TABLE clipboard_history (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     content TEXT NOT NULL UNIQUE,
                     created_at INTEGER NOT NULL);
                 INSERT INTO clipboard_history(content, created_at) VALUES('旧数据', 1);
                 PRAGMA user_version=0;",
            )
            .unwrap();
        }
        // open_db_resilient 过迁移：pinned 补上、版本写回、旧数据保留
        let conn = open_db_resilient(&db).expect("v0 旧库应平滑迁移");
        let v: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION, "版本写回");
        let pinned: i64 = conn
            .query_row("SELECT pinned FROM clipboard_history WHERE id=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(pinned, 0, "旧数据默认未固定");
        // 物化列回填（评审 P1-08）：存量数据的 head/nl_count 一次算好
        let (head, nl): (String, i64) = conn
            .query_row(
                "SELECT head, nl_count FROM clipboard_history WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(head, "旧数据");
        assert_eq!(nl, 0);
        drop(conn);
        // 幂等：重开不再执行步骤、不炸
        let conn2 = open_db_resilient(&db).expect("重开幂等");
        let v2: i64 = conn2
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v2, SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
