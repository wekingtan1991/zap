//! 数据库与图片仓库的后台维护（#26-A）
//!
//! 一次性把「库只增不减、WAL 无人回收、图片文件无人回收」三件事收进
//! 一个后台线程：
//!
//! - **图片外置迁移**：把仍内嵌在 BLOB 列的全图搬到内容寻址文件仓库
//!   （`clipimage::migrate_to_files`）。逐行校验哈希，迁移无损；失败可回退
//!   （行保持内嵌，功能不受影响）
//! - **孤儿回收**：DB 里已无引用的图片文件按宽限期后删除（延迟删除避开
//!   「入库线程刚写完、路径列还没提交」的竞态）
//! - **WAL 维护**：周期性 checkpoint，WAL 超阈值时 TRUNCATE 收缩回主库
//! - **空间回收**：新库开 `auto_vacuum=INCREMENTAL`，删行释放的页增量回收；
//!   存量库首次做一次转换（VACUUM），失败则下轮重试
//! - **诊断**：库/WAL/图片目录体积、页数、空闲页、写冲突计数落一行日志
//!
//! 线程只在后台跑：任何一步失败都只记日志，不影响前台搜索与录入。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::Connection;

use super::clipimage;
use super::clipstore::ImageStore;
use super::db;
use super::util::now_ms;

/// 维护周期：5 分钟。够密（崩溃后孤儿文件最多挂 5 分钟+宽限期）也够疏
const INTERVAL: Duration = Duration::from_secs(300);
/// 启动后首次维护的延迟：让冷启动路径先过（热键/托盘就绪优先）
const FIRST_DELAY: Duration = Duration::from_secs(20);
/// WAL 超过该字节数就 TRUNCATE 收缩（否则 PASSIVE 即可）
const WAL_TRUNCATE_BYTES: u64 = 8 * 1024 * 1024;
/// 空闲页占比超过该比例才做全量 VACUUM 转换（避免为小库反复重写）
const VACUUM_FREE_RATIO: f64 = 0.15;

/// 启动后台维护线程
pub fn spawn(db_path: PathBuf) {
    let spawned = std::thread::Builder::new()
        .name("zap-db-maint".to_string())
        .spawn(move || {
            std::thread::sleep(FIRST_DELAY);
            let store = ImageStore::from_db_path(&db_path);
            // 首轮：迁移 + 回收 + 转换（转换要重写整库，只做一次）
            cycle(&db_path, store.as_ref(), true);
            loop {
                std::thread::sleep(INTERVAL);
                cycle(&db_path, store.as_ref(), false);
            }
        });
    if spawned.is_err() {
        super::diag::log_warn("db_maint\t维护线程启动失败");
    }
}

/// 一轮维护
fn cycle(db_path: &Path, store: Option<&ImageStore>, first: bool) {
    let started = Instant::now();
    let conn = match db::open_db_resilient_writer(db_path) {
        Ok(c) => c,
        Err(e) => {
            super::diag::log_warn(&format!("db_maint\t维护连接打开失败\t{e}"));
            return;
        }
    };
    if first {
        migrate_images(&conn, store);
    }
    if let Some(store) = store {
        rehydrate_if_inline(&conn, store);
        gc_images(&conn, store);
    }
    wal_maintenance(db_path, &conn);
    reclaim_space(&conn, first);
    let stats = collect_stats(db_path, store, &conn);
    super::diag::log(&format!(
        "db_maint\tdb_bytes={}\twal_bytes={}\timg_bytes={}\timg_rows={}\tpage_count={}\tfreelist={}\tlock_err={}\tcycle_ms={:.0}",
        stats.db_bytes,
        stats.wal_bytes,
        stats.img_bytes,
        stats.img_rows,
        stats.page_count,
        stats.freelist,
        db::lock_error_count(),
        started.elapsed().as_millis() as f64
    ));
}

/// 图片外置迁移（含耗时诊断）
fn migrate_images(conn: &Connection, store: Option<&ImageStore>) {
    let Some(store) = store else {
        return;
    };
    let pending: i64 = conn
        .query_row(
            "SELECT count(*) FROM clipboard_images WHERE path='' AND length(data)>0",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if pending == 0 {
        return;
    }
    let started = Instant::now();
    let (migrated, skipped, cleared) = clipimage::migrate_to_files(conn, store);
    super::diag::log(&format!(
        "db_maint\timg_migrate\tpending={pending}\tmigrated={migrated}\tskipped={skipped}\tcleared={cleared}\telapsed_ms={:.0}",
        started.elapsed().as_millis() as f64
    ));
}

/// 孤儿图片文件回收：DB 里已无引用的文件删掉（宽限期后）
fn gc_images(conn: &Connection, store: &ImageStore) {
    let referenced = clipimage::referenced_paths(conn);
    let removed = store.sweep(&referenced, now_ms());
    if removed > 0 {
        super::diag::log(&format!("db_maint\timg_gc\tremoved={removed}"));
    }
}

/// 回退到内嵌模式（设置项 `image_store=inline`）：把外置的文件搬回 BLOB 列。
/// 搬回后 zap 完全不依赖图片目录——文件仓库出问题时的退路
fn rehydrate_if_inline(conn: &Connection, store: &ImageStore) {
    let mode = super::appconfig::get(conn, super::appconfig::KEY_IMAGE_STORE)
        .map(|v| clipimage::StoreMode::parse(&v))
        .unwrap_or(clipimage::StoreMode::File);
    if mode != clipimage::StoreMode::Inline {
        return;
    }
    let pending: i64 = conn
        .query_row(
            "SELECT count(*) FROM clipboard_images WHERE path != ''",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if pending == 0 {
        return;
    }
    let (done, failed) = clipimage::rehydrate_inline(conn, store);
    super::diag::log(&format!(
        "db_maint\timg_rehydrate\tpending={pending}\tdone={done}\tfailed={failed}"
    ));
}

/// WAL 维护：常规 PASSIVE；WAL 超阈值则 TRUNCATE 收缩回主库。
/// （此前只在退出时 checkpoint，长期挂机的 WAL 会一直涨）
fn wal_maintenance(db_path: &Path, conn: &Connection) {
    let wal = wal_path(db_path);
    let wal_bytes = file_size(&wal);
    let sql = if wal_bytes > WAL_TRUNCATE_BYTES {
        "PRAGMA wal_checkpoint(TRUNCATE);"
    } else {
        "PRAGMA wal_checkpoint(PASSIVE);"
    };
    if let Err(e) = conn.execute_batch(sql) {
        super::diag::log_warn(&format!("db_maint\twal_checkpoint 失败\t{e}"));
    }
}

/// 空间回收：
/// - 已是 INCREMENTAL 模式的库：增量回收空闲页（便宜、无需独占）
/// - 仍是 NONE 模式的存量库：首次做一次转换（VACUUM 会重写整库，失败下轮重试）
///
/// 转换只在「空闲页占比够高」时做：整库重写期间写操作会被挡，
/// 为了几十兆的回收去堵住用户的剪贴板录入不值得
fn reclaim_space(conn: &Connection, first: bool) {
    let mode: i64 = conn
        .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
        .unwrap_or(0);
    if mode == 2 {
        // INCREMENTAL：回收一批空闲页（1024 页 ≈ 4MB），便宜且不排他
        if let Err(e) = conn.execute_batch("PRAGMA incremental_vacuum(1024);") {
            super::diag::log_warn(&format!("db_maint\tincremental_vacuum 失败\t{e}"));
        }
        return;
    }
    if !first {
        return;
    }
    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap_or(0);
    let freelist: i64 = conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap_or(0);
    if !vacuum_worthwhile(page_count, freelist) {
        return;
    }
    // 存量库转换：auto_vacuum 只能在 VACUUM 时切换。失败不致命——
    // 库仍是有界的（不再随图片增长），只是空闲页不回收
    let started = Instant::now();
    match conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; VACUUM;") {
        Ok(()) => super::diag::log(&format!(
            "db_maint\tauto_vacuum 转换完成\tpage_count={page_count}\tfreelist={freelist}\telapsed_ms={:.0}",
            started.elapsed().as_millis() as f64
        )),
        Err(e) => super::diag::log_warn(&format!("db_maint\tauto_vacuum 转换失败\t{e}")),
    }
}

/// 采集诊断用的体积与页数
struct Stats {
    db_bytes: u64,
    wal_bytes: u64,
    img_bytes: u64,
    img_rows: i64,
    page_count: i64,
    freelist: i64,
}

fn collect_stats(db_path: &Path, store: Option<&ImageStore>, conn: &Connection) -> Stats {
    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap_or(0);
    let freelist: i64 = conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap_or(0);
    let img_rows: i64 = conn
        .query_row("SELECT count(*) FROM clipboard_images", [], |r| r.get(0))
        .unwrap_or(0);
    Stats {
        db_bytes: file_size(db_path),
        wal_bytes: file_size(&wal_path(db_path)),
        img_bytes: store.map(|s| s.total_size()).unwrap_or(0),
        img_rows,
        page_count,
        freelist,
    }
}

/// WAL 文件路径（zap.db-wal）
fn wal_path(db_path: &Path) -> PathBuf {
    let mut p = std::ffi::OsString::from(db_path.as_os_str());
    p.push("-wal");
    PathBuf::from(p)
}

/// 文件字节数（不存在按 0）
fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// 空闲页占比（用于判断是否值得做全量 VACUUM）
#[allow(dead_code)]
pub fn free_ratio(page_count: i64, freelist: i64) -> f64 {
    if page_count <= 0 {
        return 0.0;
    }
    freelist as f64 / page_count as f64
}

/// 是否值得做全量 VACUUM（空闲页占比超阈值）
#[allow(dead_code)]
pub fn vacuum_worthwhile(page_count: i64, freelist: i64) -> bool {
    free_ratio(page_count, freelist) > VACUUM_FREE_RATIO
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wal路径按库名派生() {
        let p = wal_path(Path::new("C:/data/zap.db"));
        assert!(p.to_string_lossy().ends_with("zap.db-wal"));
    }

    #[test]
    fn 空闲页占比判据() {
        assert_eq!(free_ratio(0, 0), 0.0);
        assert!(free_ratio(1000, 500) > 0.49);
        // 空闲页占比不高就不值得全量 VACUUM
        assert!(!vacuum_worthwhile(1000, 10));
        assert!(vacuum_worthwhile(1000, 500));
    }

    /// 维护循环在临时库上跑一轮：迁移 + GC + checkpoint 都不炸
    #[test]
    fn 维护一轮不炸() {
        let dir = std::env::temp_dir().join(format!("zap-maint-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("zap.db");
        let store = ImageStore::new(&dir);
        {
            let conn = db::open_db(&db).expect("建库");
            // 内嵌一行图片：迁移应把它搬到文件仓库
            let png = crate::providers::clipimage::encode_png(
                &(0..(4 * 2 * 4) as u8).collect::<Vec<u8>>(),
                4,
                2,
            )
            .unwrap();
            let hash = {
                use sha2::Digest;
                sha2::Sha256::digest(&png)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            };
            conn.execute(
                "INSERT INTO clipboard_images(sha256,width,height,size,data,thumb,created_at)
                 VALUES(?1,4,2,?2,?3,X'00',1)",
                rusqlite::params![hash, png.len() as i64, png],
            )
            .unwrap();
        }
        cycle(&db, Some(&store), true);
        // 迁移后库里应有路径列且 BLOB 已清
        let conn = db::open_db(&db).expect("重开");
        let (path, len): (String, i64) = conn
            .query_row(
                "SELECT path, length(data) FROM clipboard_images WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(!path.is_empty(), "迁移后应有外置路径");
        assert_eq!(len, 0, "迁移后 BLOB 应清空");
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
