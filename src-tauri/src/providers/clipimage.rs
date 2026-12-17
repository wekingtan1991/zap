//! 剪贴板图片支持：截图类条目入库 / 缩略图 / 回贴。
//! 独立表 clipboard_images（文本表 content UNIQUE 的去重语义不适用于图片），
//! 按 sha256 去重（重复复制同一张图 = 置顶刷新时间）；PNG 全图 + 72px 缩略图
//! 双份存储——列表只拖缩略图（大图按行号点查，与文本 substr 优化同思路）。
//! 编解码用 png crate（图标提取已有依赖），缩略图降采样为手写盒式滤波
//!
//! #26-A 外置：全图字节不再塞进 BLOB 列，改存内容寻址文件
//! （`clipstore::ImageStore`，`<app_data>/images/<aa>/<sha256>.png`），
//! 库里只留 hash / size / 缩略图 / 相对路径。库文件因此不再随图片无限增长
//! （本机实测：180 张图 1.8 亿字节把 zap.db 顶到 172.5MB）。
//! - 读：path 非空读文件；文件缺失/损坏回退内嵌 BLOB（迁移未完成的行仍是内嵌）
//! - 写：默认写文件；写盘失败回退内嵌（功能不中断，只是库会长）
//! - 删：删行不立即删文件——由后台 GC 按「DB 引用集合」扫孤儿后回收
//!   （延迟删除避开「入库线程刚写完、DB 还没提交路径」与「回贴正在读」的竞态）

use base64::Engine as _;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::Cursor;
use std::sync::atomic::Ordering;

use super::SearchItem;
use super::clipstore::ImageStore;
use super::util::{human_size, now_ms};

/// 单张图片入库上限（PNG 字节）：4K 截图通常 <10MB，超限视为异常输入直接放弃
pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// 缩略图最长边（像素）：列表行高有限，够辨认即可
const THUMB_MAX: u32 = 72;
/// 预览图最长边（像素）：预览窗口 720×480 CSS，2× DPR 封顶 1440×960 设备像素，
/// 再大渲染端也用不上——预览 ≠ 原始分辨率，另存为/仅复制/回贴仍走原图
pub const PREVIEW_MAX: u32 = 1440;

/// 图片字节存放模式（设置项 `image_store`）：
/// - `File`：全图外置到内容寻址文件仓库（默认，#26-A）
/// - `Inline`：全图留在 BLOB 列（回退通道：文件仓库出问题或用户要求时用）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreMode {
    File,
    Inline,
}

impl StoreMode {
    /// 从设置值解析（非法值按默认 File 回落——设置损坏不该让图片功能瘫掉）
    pub fn parse(v: &str) -> Self {
        Self::parse_strict(v).unwrap_or(StoreMode::File)
    }

    /// 严格解析：非 file/inline 一律 None。
    /// 设置落库前用（非法值不该覆盖用户已有的设置），其余读取路径用 parse
    pub fn parse_strict(v: &str) -> Option<Self> {
        if v.eq_ignore_ascii_case("inline") {
            Some(StoreMode::Inline)
        } else if v.eq_ignore_ascii_case("file") {
            Some(StoreMode::File)
        } else {
            None
        }
    }

    /// 线协议值（file / inline）
    pub fn as_str(self) -> &'static str {
        match self {
            StoreMode::File => "file",
            StoreMode::Inline => "inline",
        }
    }
}

pub fn init_table(conn: &Connection) {
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS clipboard_images (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             sha256 TEXT NOT NULL UNIQUE,
             width INTEGER NOT NULL,
             height INTEGER NOT NULL,
             size INTEGER NOT NULL,
             data BLOB NOT NULL,
             thumb BLOB NOT NULL,
             created_at INTEGER NOT NULL,
             pinned INTEGER NOT NULL DEFAULT 0,
             path TEXT NOT NULL DEFAULT ''
         );",
    );
}

/// RGBA → PNG 编码
pub fn encode_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    if rgba.len() != width as usize * height as usize * 4 {
        return Err("RGBA 数据长度与尺寸不符".into());
    }
    let mut buf = Vec::new();
    let mut encoder = png::Encoder::new(&mut buf, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    drop(writer); // 释放对 buf 的借用才能移出
    Ok(buf)
}

/// PNG → (宽, 高, RGBA)。只处理本模块编码的 PNG（恒为 RGBA8）
pub fn decode_png(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    Ok((info.width, info.height, buf[..info.buffer_size()].to_vec()))
}

/// 盒式降采样到最长边 ≤ max（等比，不放大），返回 (宽, 高, RGBA)
fn downscale(rgba: &[u8], width: u32, height: u32, max: u32) -> (u32, u32, Vec<u8>) {
    let scale = (max as f32 / width.max(height) as f32).min(1.0);
    let nw = ((width as f32 * scale).round() as u32).max(1);
    let nh = ((height as f32 * scale).round() as u32).max(1);
    if (nw, nh) == (width, height) {
        return (width, height, rgba.to_vec());
    }
    let mut out = vec![0u8; (nw * nh * 4) as usize];
    for y in 0..nh {
        let sy0 = y as u64 * height as u64 / nh as u64;
        let sy1 = ((y as u64 + 1) * height as u64 / nh as u64).max(sy0 + 1);
        for x in 0..nw {
            let sx0 = x as u64 * width as u64 / nw as u64;
            let sx1 = ((x as u64 + 1) * width as u64 / nw as u64).max(sx0 + 1);
            let (mut r, mut g, mut b, mut a) = (0u64, 0u64, 0u64, 0u64);
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let i = ((sy * width as u64 + sx) * 4) as usize;
                    r += rgba[i] as u64;
                    g += rgba[i + 1] as u64;
                    b += rgba[i + 2] as u64;
                    a += rgba[i + 3] as u64;
                }
            }
            let n = (sy1 - sy0) * (sx1 - sx0);
            let o = ((y * nw + x) * 4) as usize;
            out[o] = (r / n) as u8;
            out[o + 1] = (g / n) as u8;
            out[o + 2] = (b / n) as u8;
            out[o + 3] = (a / n) as u8;
        }
    }
    (nw, nh, out)
}

/// 入库：RGBA 全图编码 PNG + 生成缩略图 + sha256 去重（重复 = 刷新时间置顶）
/// + 保留清理。返回 (行号, 宽, 高)；超限/编码失败返回 None（静默，不入库不打扰）
///
/// #26-A：全图字节按模式落内容寻址文件（`store`），BLOB 列只留缩略图；
/// 文件写失败回退内嵌（功能不中断，只是库会长）
pub fn store(
    conn: &Connection,
    rgba: &[u8],
    width: u32,
    height: u32,
    store: &ImageStore,
    mode: StoreMode,
) -> Option<(i64, u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let png = encode_png(rgba, width, height).ok()?;
    if png.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let (tw, th, trgba) = downscale(rgba, width, height, THUMB_MAX);
    let thumb = encode_png(&trgba, tw, th).ok()?;
    let hash: String = Sha256::digest(&png)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let now = now_ms();
    // 全图字节数：预算淘汰按它累计，先于字节移交记下（外置时 data 列为空）
    let png_bytes = png.len() as i64;
    // 外置优先：文件写成功则 BLOB 列留空；写盘失败（磁盘满/权限）回退内嵌，
    // 此时功能完全不受影响，只是这条图片仍占库体积
    let (path, data): (String, Vec<u8>) = if mode == StoreMode::File {
        match store.put(&hash, &png) {
            Ok(rel) => (rel, Vec::new()),
            Err(e) => {
                super::diag::log_warn(&format!("clipimg\t图片落盘失败，回退内嵌\t{e}"));
                (String::new(), png)
            }
        }
    } else {
        (String::new(), png)
    };
    // RETURNING 直取行号（INSERT..ON CONFLICT..RETURNING 一次完成），省掉
    // 按 sha256 的二次点查。
    // 冲突分支（同图重抄）只刷时间；若旧行还内嵌（path=''）而这次是外置，
    // 顺手把旧行也切到外置——迁移前抄过的图再抄一次就完成外置。
    // 写冲突退避重试（#26-A）：后台入库线程等得起，别把截图丢掉
    let inserted: rusqlite::Result<i64> = super::db::write_retry(|| {
        conn.query_row(
            "INSERT INTO clipboard_images(sha256, width, height, size, data, thumb, created_at, path)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(sha256) DO UPDATE SET
                 created_at=excluded.created_at,
                 path=CASE WHEN clipboard_images.path='' THEN excluded.path
                           ELSE clipboard_images.path END,
                 data=CASE WHEN clipboard_images.path='' AND excluded.path!='' THEN excluded.data
                           ELSE clipboard_images.data END
             RETURNING id",
            params![hash, width, height, png_bytes, data, thumb, now, path],
            |r| r.get(0),
        )
    });
    let rowid = match inserted {
        Ok(id) => id,
        Err(e) => {
            // 入库失败此前是静默的（.ok()? 直接吞掉）：截图丢了没有任何线索。
            // 留一行诊断——尺寸与哈希前缀够定位，不含图片内容
            super::diag::log_warn(&format!(
                "clipimg\t图片入库失败\t{width}×{height}\tsha={}\t{e}",
                &hash[..8.min(hash.len())]
            ));
            return None;
        }
    };
    // 与文本表同规则：保留条数淘汰 + 字节预算淘汰，固定条目豁免
    evict(conn, store);
    Some((rowid, width, height))
}

/// 保留条数 + 字节预算淘汰：删行并回收对应的外置文件。
///
/// 文件回收只针对「本次确实删掉的行」：先取候选 id，逐个删除并用
/// `DELETE ... RETURNING path` 取回该行曾引用的文件，最后删文件——
/// 避免「删了别人的文件、留下悬空路径」。
/// 用户手动删条目/清空未固定走的是引擎路径（不即时删文件），由 GC 延迟回收：
/// 入库线程可能刚写完文件、DB 路径列还没提交，即时删会误删在途文件
fn evict(conn: &Connection, store: &ImageStore) -> usize {
    evict_with(
        conn,
        store,
        super::clipboard::RETENTION_LIMIT.load(Ordering::Relaxed),
        super::clipboard::IMAGE_BUDGET_BYTES,
    )
}

/// 淘汰（阈值可注入，便于单测锁定语义）：返回删除行数
fn evict_with(conn: &Connection, store: &ImageStore, retention: i64, budget: i64) -> usize {
    let mut ids: Vec<i64> = Vec::new();
    // 条数淘汰：固定条目豁免
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id FROM clipboard_images WHERE pinned=0 AND id NOT IN (
             SELECT id FROM clipboard_images ORDER BY created_at DESC LIMIT ?1
         )",
    ) && let Ok(rows) = stmt.query_map(params![retention], |r| r.get::<_, i64>(0))
    {
        ids.extend(rows.flatten());
    }
    // 字节预算淘汰：新→旧累计超出预算的旧行删除（固定条目不计入也不删除）
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id FROM (
             SELECT id, SUM(size) OVER (ORDER BY created_at DESC, id DESC) AS running
             FROM clipboard_images WHERE pinned=0
         ) WHERE running > ?1",
    ) && let Ok(rows) = stmt.query_map(params![budget], |r| r.get::<_, i64>(0))
    {
        ids.extend(rows.flatten());
    }
    ids.sort_unstable();
    ids.dedup();
    let mut removed = 0usize;
    let mut paths: Vec<String> = Vec::new();
    for id in ids {
        // DELETE..RETURNING 取回这行曾引用的文件：只删「确实被本次删掉」的行
        // 指向的文件，别人的文件不能碰
        let deleted: Option<String> = conn
            .query_row(
                "DELETE FROM clipboard_images WHERE id=?1 RETURNING path",
                params![id],
                |r| r.get(0),
            )
            .ok();
        if let Some(path) = deleted {
            removed += 1;
            if !path.is_empty() {
                paths.push(path);
            }
        }
    }
    for p in paths {
        store.remove(&p);
    }
    removed
}

/// 图片条目：id = "clipimg:{rowid}"，icon = 缩略图 data URL（列表直接渲染）。
/// pinned 标记沿用 📌 前缀约定（VaultRowPin 与 isPinned 共用）
#[allow(clippy::too_many_arguments)]
fn build_item(
    rowid: i64,
    w: u32,
    h: u32,
    size: i64,
    thumb: Vec<u8>,
    created_at: i64,
    now: i64,
    pinned: bool,
) -> SearchItem {
    let title = format!("图片 {w}×{h}");
    SearchItem {
        id: format!("clipimg:{rowid}"),
        title,
        subtitle: format!(
            "剪贴板图片 · {} · {}，Enter 回贴",
            human_size(size as usize),
            super::clipboard::ago(created_at, now)
        ),
        kind: "clipimg".into(),
        // target = 行号：回贴按行号点查全图
        target: rowid.to_string(),
        icon: Some(format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(thumb)
        )),
        icon_key: None,
        pinned,
        score: 0.0,
    }
}

/// 空查询（面板呼出）时的图片条目：固定置顶 + 时间倒序，
/// 返回 (pinned, created_at, item) 供调用方与文本条目按同键合并排序
pub fn search_recent(conn: &Connection, limit: usize) -> Vec<(i64, i64, SearchItem)> {
    let now = now_ms();
    // prepare_cached（审计 G1）：每击键路径免重复编译 SQL
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT id, width, height, size, thumb, created_at, pinned FROM clipboard_images
         ORDER BY pinned DESC, created_at DESC LIMIT ?1",
    ) else {
        return Vec::new();
    };
    let rows = stmt
        .query_map(params![limit as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Vec<u8>>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })
        .into_iter()
        .flatten()
        .flatten()
        .collect::<Vec<_>>();
    rows.into_iter()
        .map(|(id, w, h, size, thumb, t, pinned)| {
            (
                pinned,
                t,
                build_item(id, w as u32, h as u32, size, thumb, t, now, pinned == 1),
            )
        })
        .collect()
}

/// 图片行（锁内只取这一份：纯 DB 点查，零文件 IO）。
/// 拆成「行」与「字节」两段是为了锁纪律（#25）：读文件是磁盘 IO，不能占着
/// 共享连接锁——搜索与账号库动作都在等这把锁。
///
/// ⚠️ inline 模式（回退通道）下 data 列非空，这里会在锁内拷一份全图字节
/// （沿用旧实现的行为）。默认的外置模式下 data 恒为空，锁内代价为零；
/// 真正要根治得给引擎另开一条只读连接，不是本 PR 的范围
pub struct ImageRow {
    pub width: u32,
    pub height: u32,
    pub size: i64,
    pub created_at: i64,
    pub pinned: bool,
    /// 外置文件的相对路径；空 = 字节仍在 data 列（迁移未完成或回退模式）
    pub path: String,
    /// 内嵌字节（外置后为空）
    pub data: Vec<u8>,
}

/// 按行号取图片行：历史保留期内行号恒有效，已被清理返回 None
pub fn row(conn: &Connection, id: i64) -> Option<ImageRow> {
    conn.query_row(
        "SELECT width, height, size, created_at, pinned, path, data FROM clipboard_images WHERE id=?1",
        params![id],
        |r| {
            Ok(ImageRow {
                width: r.get::<_, i64>(0)? as u32,
                height: r.get::<_, i64>(1)? as u32,
                size: r.get::<_, i64>(2)?,
                created_at: r.get::<_, i64>(3)?,
                pinned: r.get::<_, i64>(4)? == 1,
                path: r.get::<_, String>(5)?,
                data: r.get::<_, Vec<u8>>(6)?,
            })
        },
    )
    .ok()
}

/// 取图片字节（锁外做）：path 非空读文件；文件缺失/读失败回退内嵌 BLOB
/// （迁移未完成的行仍是内嵌；文件被外部删掉时至少还有一份可读）。
/// 两处都没有 = 图片确实不可得，返回 None
pub fn load_payload(store: &ImageStore, row: &ImageRow) -> Option<Vec<u8>> {
    if !row.path.is_empty() {
        match store.read(&row.path) {
            Ok(bytes) if !bytes.is_empty() => return Some(bytes),
            Ok(_) => {}
            Err(e) => {
                super::diag::log_warn(&format!("clipimg\t图片文件读失败，回退内嵌\t{e}"));
            }
        }
    }
    if !row.data.is_empty() {
        return Some(row.data.clone());
    }
    None
}

/// 图片行 + 全图字节（预览面板取数，审计 B3 由按位解包的 6 元组收拢成结构体）。
/// 行本身内嵌：width/height/size/created_at/pinned 只在行里有一份
pub struct ImageFull {
    /// 行元信息（尺寸/时间/固定态）
    pub row: ImageRow,
    /// 全图 PNG 字节
    pub png: Vec<u8>,
}

/// 图片行 + 字节 → 预览面板负载（文件 IO 在锁外由调用方编排）。
/// 行按值传入——inline 路径下行里带全图字节，克隆会白拷一份
pub fn load_full(store: &ImageStore, row: ImageRow) -> Option<ImageFull> {
    let png = load_payload(store, &row)?;
    Some(ImageFull { row, png })
}

/// 库里当前被引用的外置路径集合（GC 扫孤儿用）。path 为空的行不产出条目
pub fn referenced_paths(conn: &Connection) -> HashSet<String> {
    let mut set = HashSet::new();
    if let Ok(mut stmt) = conn.prepare("SELECT path FROM clipboard_images WHERE path != ''")
        && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
    {
        set.extend(rows.flatten());
    }
    set
}

/// 外置迁移：把仍内嵌的行搬到文件仓库。
///
/// 步骤（每行独立可重入，进程崩了也不留半截状态）：
/// 1. 读出行内字节，校验 sha256(字节) 与行内 sha256 列一致（不一致 = 行已损坏，跳过）
/// 2. 按内容寻址写文件（同名即同内容，重复执行是幂等的）
/// 3. 回读文件校验哈希一致 → 置 path（此刻起该行走文件）
/// 4. 全部行处理完，再统一清 data 列（清空前任何一行都可读：path 有值读文件，
///    path 为空读 BLOB）
///
/// 返回 (迁出行数, 跳过行数, 清空的行数)
pub fn migrate_to_files(conn: &Connection, store: &ImageStore) -> (usize, usize, usize) {
    let mut migrated = 0usize;
    let mut skipped = 0usize;
    let Ok(mut stmt) =
        conn.prepare("SELECT id, sha256 FROM clipboard_images WHERE path='' AND length(data)>0")
    else {
        return (0, 0, 0);
    };
    // 先只取 (id, sha256)，**不取字节**：180 张 × 1MB 的 BLOB 一次性读进内存
    // 就是 180MB 峰值——本 PR 的核心命题恰恰是不该有这种峰值
    let targets: Vec<(i64, String)> = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    drop(stmt);
    for (id, sha) in targets {
        // 逐行取字节：同一时刻只有一张图在内存里
        let Ok(data) = conn.query_row(
            "SELECT data FROM clipboard_images WHERE id=?1",
            params![id],
            |r| r.get::<_, Vec<u8>>(0),
        ) else {
            skipped += 1;
            continue;
        };
        // 行内字节与 sha 列必须自洽——不自洽说明这行本来就坏了，动它只会把
        // 损坏传播到文件系统
        if sha256_hex(&data) != sha {
            skipped += 1;
            continue;
        }
        let rel = match store.put(&sha, &data) {
            Ok(r) => r,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        // 回读校验：文件内容哈希必须等于行内哈希（迁移无损的硬保证）
        match store.read(&rel) {
            Ok(bytes) if sha256_hex(&bytes) == sha => {
                if conn
                    .execute(
                        "UPDATE clipboard_images SET path=?1 WHERE id=?2",
                        params![rel, id],
                    )
                    .is_ok()
                {
                    migrated += 1;
                } else {
                    skipped += 1;
                }
            }
            _ => {
                skipped += 1;
                store.remove(&rel);
            }
        }
    }
    // 全部行都已指向文件后再清 BLOB：清空前内嵌与文件两份都在，随时可读。
    // 只清仍有字节的行（length(data)>0）——已清过的行再 UPDATE 也会被 SQLite
    // 计入「改动行数」，会让幂等性断言看着像迁移了内容
    let cleared = conn
        .execute(
            "UPDATE clipboard_images SET data = X'' WHERE path != '' AND length(data)>0",
            [],
        )
        .unwrap_or(0);
    (migrated, skipped, cleared)
}

/// 回退通道：把外置的文件搬回 BLOB 列（path 清空），文件随后由 GC 回收。
/// 用于「文件仓库出问题 / 用户要求回到旧形态」——搬回后 zap 完全不依赖
/// 图片目录。返回 (搬回行数, 失败行数)
pub fn rehydrate_inline(conn: &Connection, store: &ImageStore) -> (usize, usize) {
    let mut done = 0usize;
    let mut failed = 0usize;
    let Ok(mut stmt) = conn.prepare("SELECT id, path FROM clipboard_images WHERE path != ''")
    else {
        return (0, 0);
    };
    let rows: Vec<(i64, String)> = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    drop(stmt);
    for (id, path) in rows {
        match store.read(&path) {
            Ok(bytes) if !bytes.is_empty() => {
                if conn
                    .execute(
                        "UPDATE clipboard_images SET data=?1, path='' WHERE id=?2",
                        params![bytes, id],
                    )
                    .is_ok()
                {
                    done += 1;
                } else {
                    failed += 1;
                }
            }
            _ => failed += 1,
        }
    }
    (done, failed)
}

/// 字节的 sha256 十六进制串（迁移校验用）
fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// 预览图降采样：全图 PNG 按 PREVIEW_MAX 压缩，最长边不超限的原样返回。
/// 只处理本模块编码的 PNG（恒为 RGBA8）。调用方在锁外 spawn_blocking 里跑——
/// 大图解码/编码几十毫秒级，不占 clip 锁
pub fn preview_png(png: &[u8]) -> Result<Vec<u8>, String> {
    let (w, h, rgba) = decode_png(png)?;
    if w.max(h) <= PREVIEW_MAX {
        return Ok(png.to_vec());
    }
    let (nw, nh, small) = downscale(&rgba, w, h, PREVIEW_MAX);
    encode_png(&small, nw, nh)
}

/// 行号是否仍有图片：open_item 的同步错误路径用，只探存在性不拖 PNG 大字段
pub fn exists(conn: &Connection, id: i64) -> bool {
    conn.query_row(
        "SELECT 1 FROM clipboard_images WHERE id=?1",
        params![id],
        |_| Ok(()),
    )
    .is_ok()
}

/// 图片表固定/取消固定（返回操作后状态）：由 engine.clip_image_pin 直连，
/// 前端图片条目按 kind 分流到 clipimg_pin——不经过 clip_pin 的文本表兜底
/// （撞号时会固定到同号文本行）
pub fn pin_toggle(conn: &Connection, id: i64) -> Result<bool, String> {
    let changed = conn
        .execute(
            "UPDATE clipboard_images SET pinned = 1 - pinned WHERE id=?1",
            params![id],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("条目不存在".into());
    }
    let pinned: i64 = conn
        .query_row(
            "SELECT pinned FROM clipboard_images WHERE id=?1",
            params![id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    Ok(pinned == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn mem_conn() -> Connection {
        crate::providers::db::open_db(Path::new(":memory:")).expect("mem db")
    }

    /// 临时图片仓库目录（每次测试独立，避免互相污染）
    fn temp_store(prefix: &str) -> (PathBuf, ImageStore) {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let store = ImageStore::new(&dir);
        (dir, store)
    }

    /// 确定性伪随机 RGBA（同尺寸同内容，用于去重断言）
    fn sample(w: u32, h: u32) -> Vec<u8> {
        (0..w as usize * h as usize * 4)
            .map(|i| (i % 251) as u8)
            .collect()
    }

    #[test]
    fn png编解码往返() {
        let src = sample(4, 2);
        let png = encode_png(&src, 4, 2).unwrap();
        let (w, h, rgba) = decode_png(&png).unwrap();
        assert_eq!((w, h), (4, 2));
        assert_eq!(rgba, src);
    }

    #[test]
    fn 入库去重与尺寸() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-dup");
        let (id1, w, h) = store(&conn, &sample(4, 2), 4, 2, &files, StoreMode::File).expect("入库");
        assert_eq!((w, h), (4, 2));
        // 同图再入库：sha256 去重为同一行（时间刷新）
        let (id2, _, _) =
            store(&conn, &sample(4, 2), 4, 2, &files, StoreMode::File).expect("重复入库");
        assert_eq!(id1, id2, "同图应去重为同一行");
        // 不同图另起一行
        let mut other = sample(4, 2);
        other[0] = 255;
        let (id3, _, _) = store(&conn, &other, 4, 2, &files, StoreMode::File).expect("不同图入库");
        assert_ne!(id1, id3);
        let items = search_recent(&conn, 10);
        assert_eq!(items.len(), 2);
        let first = &items[0].2;
        assert!(first.id.starts_with("clipimg:"));
        assert!(
            first
                .icon
                .as_deref()
                .unwrap_or("")
                .starts_with("data:image/png"),
            "icon 应为缩略图 data URL"
        );
        assert!(first.title.contains('×'), "标题应含尺寸");
        // 尺寸为 0 拒绝
        assert!(store(&conn, &[], 0, 0, &files, StoreMode::File).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 缩略图降采样() {
        let src = sample(200, 100);
        let (nw, nh, out) = downscale(&src, 200, 100, THUMB_MAX);
        assert_eq!((nw, nh), (72, 36), "等比缩到最长边 72");
        assert_eq!(out.len(), (nw * nh * 4) as usize);
        // 不放大：小图原样返回
        let small = sample(8, 8);
        let (w2, h2, out2) = downscale(&small, 8, 8, THUMB_MAX);
        assert_eq!((w2, h2), (8, 8));
        assert_eq!(out2.len(), small.len());
    }

    #[test]
    fn 预览降采样小图原样() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-preview1");
        let (id, _, _) =
            store(&conn, &sample(600, 400), 600, 400, &files, StoreMode::File).expect("入库");
        let row = row(&conn, id).expect("取行");
        let png = load_full(&files, row).expect("取全图").png;
        let out = preview_png(&png).expect("预览");
        assert_eq!(out, png, "最长边不超上限应原样返回不重编码");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 预览降采样大图压到上限() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-preview2");
        let (id, _, _) = store(
            &conn,
            &sample(2000, 1000),
            2000,
            1000,
            &files,
            StoreMode::File,
        )
        .expect("入库");
        let row = row(&conn, id).expect("取行");
        let png = load_full(&files, row).expect("取全图").png;
        let out = preview_png(&png).expect("预览");
        let (w, h, rgba) = decode_png(&out).expect("解码预览图");
        assert_eq!((w, h), (PREVIEW_MAX, 720), "等比压到最长边 1440");
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pin_toggle文本表未中时落图片表() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-pin1");
        let (img_id, _, _) =
            store(&conn, &sample(4, 2), 4, 2, &files, StoreMode::File).expect("入库");
        assert!(super::super::clipboard::pin_toggle(&conn, img_id).unwrap());
        let pinned: i64 = conn
            .query_row(
                "SELECT pinned FROM clipboard_images WHERE id=?1",
                params![img_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pinned, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 预览元信息一条带回() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-meta");
        let (id, w, h) = store(&conn, &sample(6, 3), 6, 3, &files, StoreMode::File).expect("入库");
        let img = row(&conn, id).expect("取行");
        let meta = load_full(&files, img).expect("取全图");
        assert_eq!((meta.row.width, meta.row.height), (w, h));
        assert_eq!(
            meta.png.len(),
            meta.row.size as usize,
            "size 应等于 PNG 字节数"
        );
        assert!(meta.row.created_at > 0);
        assert!(!meta.row.pinned);
        // 不存在行号返回 None（已被清理的预览路径据此报错）
        assert!(row(&conn, id + 999).is_none());
        // 固定态随行读取（预览面板固定按钮的初始态）
        super::super::clipboard::pin_toggle(&conn, id).unwrap();
        let img2 = row(&conn, id).expect("取行");
        assert!(load_full(&files, img2).unwrap().row.pinned);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 图片表固定不带动同号文本行() {
        // 两表自增序列独立，同号在真实库里必然出现；撞号时文本表先命中的
        // 兜底链路会固定到文本行——图片表路径必须只动图片表
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-pin2");
        let (img_id, _, _) =
            store(&conn, &sample(4, 2), 4, 2, &files, StoreMode::File).expect("入库");
        conn.execute(
            "INSERT INTO clipboard_history(id, content, created_at) VALUES(?1, '同号文本行', 1)",
            params![img_id],
        )
        .unwrap();
        assert!(pin_toggle(&conn, img_id).unwrap());
        let text_pinned: i64 = conn
            .query_row(
                "SELECT pinned FROM clipboard_history WHERE id=?1",
                params![img_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(text_pinned, 0, "同号文本行不得被带动");
        let img_pinned: i64 = conn
            .query_row(
                "SELECT pinned FROM clipboard_images WHERE id=?1",
                params![img_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(img_pinned, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 保留清理与固定豁免() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-retain");
        let (keep, _, _) =
            store(&conn, &sample(4, 2), 4, 2, &files, StoreMode::File).expect("入库");
        super::super::clipboard::pin_toggle(&conn, keep).unwrap();
        let mut other = sample(4, 2);
        other[0] = 1;
        store(&conn, &other, 4, 2, &files, StoreMode::File).expect("入库");
        let mut third = sample(4, 2);
        third[0] = 2;
        store(&conn, &third, 4, 2, &files, StoreMode::File).expect("入库");
        // 只留 1 条：固定者存活
        conn.execute(
            "DELETE FROM clipboard_images WHERE pinned=0 AND id NOT IN (
                 SELECT id FROM clipboard_images ORDER BY created_at DESC LIMIT 1
             )",
            [],
        )
        .unwrap();
        assert!(row(&conn, keep).is_some(), "固定图片不被清理");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 未固定总字节预算淘汰（评审 P1-08）：新→旧累计超预算的旧行删除，
    /// 固定条目豁免且不计入预算
    #[test]
    fn 字节预算淘汰固定豁免() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-budget");
        // 三张图，created_at 递增（A 最旧 C 最新），size 由 store 按编码实长记
        let (a, _, _) = store(&conn, &sample(4, 2), 4, 2, &files, StoreMode::File).expect("入库");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let (b, _, _) = {
            let mut s = sample(4, 2);
            s[0] = 1;
            store(&conn, &s, 4, 2, &files, StoreMode::File).expect("入库")
        };
        std::thread::sleep(std::time::Duration::from_millis(2));
        let (c, _, _) = {
            let mut s = sample(4, 2);
            s[0] = 2;
            store(&conn, &s, 4, 2, &files, StoreMode::File).expect("入库")
        };
        let size_of = |id: i64| -> i64 {
            conn.query_row("SELECT size FROM clipboard_images WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
        };
        let (sa, sb, sc) = (size_of(a), size_of(b), size_of(c));
        // 预算 = A+B 的总大小：C 最旧方向超限 → A 删，B/C 存活
        let removed = evict_with(&conn, &files, 500, sa + sb + sc - 1);
        assert_eq!(removed, 1, "只删最旧的超额一张");
        assert!(row(&conn, a).is_none(), "最旧的 A 被预算淘汰");
        assert!(row(&conn, b).is_some() && row(&conn, c).is_some());
        // 固定豁免：固定 B 后再压预算，B 存活（不在统计也不在删除范围）
        super::super::clipboard::pin_toggle(&conn, b).unwrap();
        let removed = evict_with(&conn, &files, 500, sc);
        assert_eq!(removed, 0, "只剩固定+最新一条，无未固定超额");
        assert!(row(&conn, b).is_some(), "固定图片预算豁免");
        assert!(row(&conn, c).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------- #26-A 外置 ----------

    /// 外置入库：库里不再留全图字节，只留 hash/size/缩略图/相对路径
    #[test]
    fn 外置入库库里不留全图字节() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-ext");
        let (id, _, _) = store(&conn, &sample(8, 6), 8, 6, &files, StoreMode::File).expect("入库");
        let row = row(&conn, id).expect("取行");
        assert!(row.data.is_empty(), "外置后 BLOB 列必须为空");
        assert!(!row.path.is_empty(), "外置后应有相对路径");
        assert!(files.exists(&row.path), "图片文件应在位");
        // 字节仍能取回（回贴/预览路径）
        let bytes = load_payload(&files, &row).expect("取字节");
        assert!(!bytes.is_empty());
        // 缩略图仍在库里（列表渲染靠它，不必读文件）
        let thumb: Vec<u8> = conn
            .query_row(
                "SELECT thumb FROM clipboard_images WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!thumb.is_empty(), "缩略图留在库内");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 内嵌模式：字节留在库里，path 为空（回退通道）
    #[test]
    fn 内嵌模式不落文件() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-inline");
        let (id, _, _) =
            store(&conn, &sample(8, 6), 8, 6, &files, StoreMode::Inline).expect("入库");
        let row = row(&conn, id).expect("取行");
        assert!(row.path.is_empty(), "内嵌模式不应有路径");
        assert!(!row.data.is_empty(), "内嵌模式字节留在库里");
        assert!(load_payload(&files, &row).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 迁移无损：内嵌行搬进文件仓库后字节逐字节一致，库里 BLOB 清空
    #[test]
    fn 迁移无损且可重复执行() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-migrate");
        let (id, _, _) =
            store(&conn, &sample(16, 12), 16, 12, &files, StoreMode::Inline).expect("入库");
        let before = row(&conn, id).expect("取行");
        let original = before.data.clone();
        assert!(!original.is_empty());

        let (migrated, skipped, cleared) = migrate_to_files(&conn, &files);
        assert_eq!((migrated, skipped), (1, 0), "一行应成功迁移");
        assert_eq!(cleared, 1, "BLOB 应被清空");

        let after = row(&conn, id).expect("取行");
        assert!(after.data.is_empty(), "迁移后 BLOB 应为空");
        assert!(!after.path.is_empty(), "迁移后应有路径");
        assert_eq!(
            load_payload(&files, &after).unwrap(),
            original,
            "字节必须逐字节一致"
        );

        // 幂等：再跑一次无事可做
        let (m2, s2, c2) = migrate_to_files(&conn, &files);
        assert_eq!((m2, s2, c2), (0, 0, 0), "迁移必须幂等");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 迁移跳过损坏行：sha256 列与字节不自洽的行不动（不把损坏传播到文件系统）
    #[test]
    fn 迁移跳过哈希不自洽的行() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-migrate-bad");
        conn.execute(
            "INSERT INTO clipboard_images(sha256, width, height, size, data, thumb, created_at)
             VALUES('deadbeef', 2, 2, 4, X'01020304', X'00', 1)",
            [],
        )
        .unwrap();
        let (migrated, skipped, _) = migrate_to_files(&conn, &files);
        assert_eq!(migrated, 0, "不自洽的行不应迁移");
        assert_eq!(skipped, 1, "不自洽的行应被跳过");
        let img = row(&conn, 1).expect("取行");
        assert!(img.path.is_empty(), "被跳过的行不应有路径");
        assert!(!img.data.is_empty(), "被跳过的行字节应仍在库里");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回退通道：文件搬回 BLOB 后 zap 不再依赖图片目录
    #[test]
    fn 回退搬回内嵌() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-rehydrate");
        let (id, _, _) = store(&conn, &sample(8, 6), 8, 6, &files, StoreMode::File).expect("入库");
        let original = load_payload(&files, &row(&conn, id).unwrap()).unwrap();
        let (done, failed) = rehydrate_inline(&conn, &files);
        assert_eq!((done, failed), (1, 0));
        let after = row(&conn, id).expect("取行");
        assert!(after.path.is_empty(), "回退后路径应清空");
        assert_eq!(after.data, original, "字节应搬回库里");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 淘汰联动：行被淘汰时对应图片文件一并回收（不留悬空文件）
    #[test]
    fn 淘汰联动回收文件() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-evict-file");
        let (a, _, _) = store(&conn, &sample(4, 2), 4, 2, &files, StoreMode::File).expect("入库");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let mut s = sample(4, 2);
        s[0] = 7;
        let (b, _, _) = store(&conn, &s, 4, 2, &files, StoreMode::File).expect("入库");
        let path_a = row(&conn, a).unwrap().path;
        let path_b = row(&conn, b).unwrap().path;
        assert!(files.exists(&path_a) && files.exists(&path_b));
        // 只留最新一条 → A 被淘汰
        let removed = evict_with(&conn, &files, 1, i64::MAX);
        assert_eq!(removed, 1);
        assert!(!files.exists(&path_a), "被淘汰行的文件应回收");
        assert!(files.exists(&path_b), "存活行的文件必须保留");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #26-A 验收口径：180 张图片迁移后逐张可读（= 预览/回贴的取字节路径），
    /// 且能整体回滚到内嵌形态
    #[test]
    fn 一百八十张迁移后逐张可读且可回滚() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-180");
        // 180 张（64×64，够走通真实流程又不吃测试机内存）
        let mut originals: Vec<(i64, Vec<u8>)> = Vec::new();
        for i in 0..180u32 {
            let mut s = sample(64, 64);
            // 每张图改一个字节（值与原字节不同）——否则 180 张内容相同会被
            // sha256 去重成一行，测的就不是「180 张」了
            let idx = (i as usize) % s.len();
            s[idx] = ((i + 100) % 251) as u8;
            let (id, _, _) = store(&conn, &s, 64, 64, &files, StoreMode::Inline).expect("入库");
            let orig = row(&conn, id).expect("取行").data.clone();
            originals.push((id, orig));
        }
        let (migrated, skipped, cleared) = migrate_to_files(&conn, &files);
        assert_eq!((migrated, skipped, cleared), (180, 0, 180));
        // 逐张可读：字节必须逐字节一致（预览/回贴走的就是这条路径）
        for (id, orig) in &originals {
            let r = row(&conn, *id).expect("取行");
            assert!(!r.path.is_empty(), "迁移后应有外置路径");
            assert!(r.data.is_empty(), "迁移后 BLOB 应清空");
            let bytes = load_payload(&files, &r).expect("取字节");
            assert_eq!(&bytes, orig, "迁移必须无损");
        }
        // 回滚：搬回内嵌后逐张仍可读
        let (done, failed) = rehydrate_inline(&conn, &files);
        assert_eq!((done, failed), (180, 0));
        for (id, orig) in &originals {
            let r = row(&conn, *id).expect("取行");
            assert!(r.path.is_empty(), "回滚后路径应清空");
            assert_eq!(&r.data, orig, "回滚后字节应一致");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 存储模式解析：宽松（坏值回落默认）与严格（坏值为 None）两种口径
    #[test]
    fn 存储模式解析口径() {
        assert_eq!(StoreMode::parse("inline"), StoreMode::Inline);
        assert_eq!(StoreMode::parse("file"), StoreMode::File);
        assert_eq!(
            StoreMode::parse("INLINE"),
            StoreMode::Inline,
            "大小写不敏感"
        );
        assert_eq!(StoreMode::parse("garbage"), StoreMode::File, "坏值回落默认");
        // 严格口径：设置落库前用，坏值不覆盖用户已有设置
        assert_eq!(StoreMode::parse_strict("inline"), Some(StoreMode::Inline));
        assert_eq!(StoreMode::parse_strict("file"), Some(StoreMode::File));
        assert_eq!(StoreMode::parse_strict("garbage"), None);
        assert_eq!(StoreMode::File.as_str(), "file");
        assert_eq!(StoreMode::Inline.as_str(), "inline");
    }

    /// 同图重抄：旧行还内嵌时顺手切到外置（迁移前抄过的图，再抄一次即完成外置）
    #[test]
    fn 重抄内嵌图自动切外置() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-refile");
        let (id, _, _) =
            store(&conn, &sample(8, 6), 8, 6, &files, StoreMode::Inline).expect("入库");
        assert!(row(&conn, id).unwrap().path.is_empty(), "初始应内嵌");
        // 同图再抄一次（这次走外置）
        let (id2, _, _) = store(&conn, &sample(8, 6), 8, 6, &files, StoreMode::File).expect("重抄");
        assert_eq!(id, id2, "同图仍是同一行");
        let img = row(&conn, id).expect("取行");
        assert!(!img.path.is_empty(), "重抄后应切到外置");
        assert!(img.data.is_empty(), "重抄后 BLOB 应清空");
        assert!(files.exists(&img.path), "外置文件应在位");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 被引用的路径集合供 GC 用（孤儿判定的事实源）
    #[test]
    fn 引用路径集合只含外置行() {
        let conn = mem_conn();
        let (dir, files) = temp_store("zap-clipimage-refs");
        store(&conn, &sample(4, 2), 4, 2, &files, StoreMode::File).expect("入库");
        store(&conn, &sample(4, 3), 4, 3, &files, StoreMode::Inline).expect("入库");
        let refs = referenced_paths(&conn);
        assert_eq!(refs.len(), 1, "只有外置行产出路径");
        assert!(refs.iter().next().unwrap().ends_with(".png"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
