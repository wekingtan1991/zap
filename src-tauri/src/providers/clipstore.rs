//! 剪贴板图片外置存储（#26-A）：内容寻址文件仓库。
//!
//! 背景：180 张剪贴板图片约 1.8 亿字节整块塞在 SQLite 的 BLOB 列里，库文件
//! 随之膨胀（本机实测 172.5MB），WAL checkpoint 每次都要重写这些页，备份与
//! 复制成本一起上去。把 PNG 字节外置到 `<app_data>/images/<aa>/<sha256>.png`，
//! 库里只留 hash / size / 缩略图 / 相对路径——同内容天然去重，删条目即删文件。
//!
//! 三条硬约束：
//! - **内容寻址**：文件名 = sha256(PNG)。同图重复复制不重复占空间；哈希碰撞
//!   概率可忽略（sha256），故「同名即同内容」是安全前提。
//! - **原子写**：先写 `.tmp` 再改名。半截文件绝不能被当成有效图片读出来。
//! - **路径白名单**：相对路径只允许 `<2 位十六进制>/<64 位十六进制>.png`。
//!   路径来自数据库，不可全信——越界形态（`../`、绝对路径、盘符）一律拒绝。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// 图片仓库根目录名（放在应用数据目录下，与 zap.db 同级）
pub const IMAGES_DIR: &str = "images";

/// 孤儿清扫的宽限期：文件写入后这段时间内不删——入库与清扫并发时，
/// 刚写好的文件还没落进 DB（路径列还没提交）会被误判成孤儿。
/// 10 分钟足够覆盖「写文件 → 提交行」的空窗（毫秒级），又不会让磁盘占用
/// 被删掉的图片长期撑住
const ORPHAN_GRACE_MS: i64 = 10 * 60 * 1000;

/// 内容寻址图片仓库。零拷贝地持有根目录路径，克隆便宜
#[derive(Debug, Clone)]
pub struct ImageStore {
    root: PathBuf,
}

impl ImageStore {
    /// 由应用数据目录构造（`<data>/images`）
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join(IMAGES_DIR),
        }
    }

    /// 由数据库文件路径构造（`<db 同级目录>/images`）。无父目录时退回库自身
    /// 所在目录——调用方不必各自写兜底
    pub fn from_db_path(db_path: &Path) -> Self {
        let dir = db_path.parent().unwrap_or(db_path);
        Self::new(dir)
    }

    /// 哈希 → 相对路径（分片目录避免单目录堆几千个文件）
    pub fn rel_path_for(hash: &str) -> String {
        let shard = &hash[..2.min(hash.len())];
        format!("{shard}/{hash}.png")
    }

    /// 相对路径 → 绝对路径。非法路径返回 None（越界防护的唯一入口）
    fn abs(&self, rel: &str) -> Option<PathBuf> {
        if !is_valid_rel(rel) {
            return None;
        }
        Some(self.root.join(rel))
    }

    /// 写入图片字节：内容寻址落盘，返回相对路径。
    /// 已存在且长度一致（同哈希即同内容）直接复用，不重复写盘
    pub fn put(&self, hash: &str, bytes: &[u8]) -> Result<String, String> {
        let rel = Self::rel_path_for(hash);
        let abs = self.abs(&rel).ok_or_else(|| "图片哈希非法".to_string())?;
        if let Ok(meta) = std::fs::metadata(&abs)
            && meta.len() == bytes.len() as u64
        {
            return Ok(rel);
        }
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("建图片目录失败：{e}"))?;
        }
        // 原子写：.tmp 写完再改名。Windows 的 rename 不覆盖已存在文件，
        // 故先删旧文件（同名即同内容，删了重写等价）
        let tmp = abs.with_extension("png.tmp");
        std::fs::write(&tmp, bytes).map_err(|e| format!("写图片临时文件失败：{e}"))?;
        if abs.exists() {
            let _ = std::fs::remove_file(&abs);
        }
        std::fs::rename(&tmp, &abs).map_err(|e| format!("图片落盘失败：{e}"))?;
        Ok(rel)
    }

    /// 读回图片字节。文件缺失/损坏返回 Err（调用方回退内嵌 BLOB）
    pub fn read(&self, rel: &str) -> Result<Vec<u8>, String> {
        let abs = self.abs(rel).ok_or_else(|| "图片路径非法".to_string())?;
        std::fs::read(&abs).map_err(|e| format!("读图片文件失败：{e}"))
    }

    /// 文件是否在位（仅测试与诊断用）
    #[cfg(test)]
    pub fn exists(&self, rel: &str) -> bool {
        self.abs(rel).is_some_and(|p| p.exists())
    }

    /// 删除图片文件（条���被删时联动）。不存在也算成功
    pub fn remove(&self, rel: &str) {
        if let Some(abs) = self.abs(rel) {
            let _ = std::fs::remove_file(abs);
        }
    }

    /// 仓库总字节数（递归求和）。用于诊断与预算展示
    pub fn total_size(&self) -> u64 {
        fn walk(dir: &Path) -> u64 {
            let Ok(rd) = std::fs::read_dir(dir) else {
                return 0;
            };
            rd.flatten()
                .map(|e| {
                    let Ok(meta) = e.metadata() else {
                        return 0;
                    };
                    if meta.is_dir() {
                        walk(&e.path())
                    } else {
                        meta.len()
                    }
                })
                .sum()
        }
        walk(&self.root)
    }

    /// 孤儿清扫：删掉 DB 里已无引用的图片文件，返回删除数量。
    ///
    /// 误删风险有两处，都用保守策略挡住：
    /// - 并发写入：文件刚落盘、DB 路径列还没提交 → 宽限期内不动。
    /// - 引用查询不完整：调用方须传入**全部**被引用的相对路径集合。
    pub fn sweep(&self, referenced: &HashSet<String>, now_ms: i64) -> usize {
        let mut removed = 0usize;
        let Ok(rd) = std::fs::read_dir(&self.root) else {
            return 0;
        };
        for shard in rd.flatten() {
            if !shard.path().is_dir() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(shard.path()) else {
                continue;
            };
            for f in files.flatten() {
                let path = f.path();
                if !path.is_file() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                // .tmp 是写入中间态：超过宽限期仍未改名说明写入方崩了，可清
                let rel = format!("{}/{}", shard.file_name().to_string_lossy(), name);
                if name.ends_with(".tmp") {
                    if older_than_ms(&path, now_ms, ORPHAN_GRACE_MS) {
                        let _ = std::fs::remove_file(&path);
                        removed += 1;
                    }
                    continue;
                }
                if !is_valid_rel(&rel) || referenced.contains(&rel) {
                    continue;
                }
                if older_than_ms(&path, now_ms, ORPHAN_GRACE_MS) {
                    let _ = std::fs::remove_file(&path);
                    removed += 1;
                }
            }
        }
        removed
    }
}

/// 相对路径白名单：`<2 位十六进制分片>/<64 位十六进制>.png`
fn is_valid_rel(rel: &str) -> bool {
    let mut it = rel.split('/');
    let (Some(shard), Some(name), None) = (it.next(), it.next(), it.next()) else {
        return false;
    };
    if shard.len() != 2 || !shard.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let Some(stem) = name.strip_suffix(".png") else {
        return false;
    };
    stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 文件最后修改时间是否早于 now_ms - grace_ms
fn older_than_ms(path: &Path, now_ms: i64, grace_ms: i64) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let Ok(d) = modified.duration_since(std::time::UNIX_EPOCH) else {
        return false;
    };
    let mtime = d.as_millis() as i64;
    now_ms.saturating_sub(mtime) > grace_ms
}

#[cfg(test)]
mod tests {
    use super::super::util::now_ms;
    use super::*;

    fn fresh_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn 写入读回内容一致且同名复用() {
        let dir = fresh_dir("zap-clipstore-test");
        let store = ImageStore::new(&dir);
        let rel = store.put(HASH, b"png-bytes").unwrap();
        assert_eq!(rel, format!("01/{HASH}.png"));
        assert_eq!(store.read(&rel).unwrap(), b"png-bytes");
        // 同哈希重复写：不重复占空间，读回仍是原内容
        let rel2 = store.put(HASH, b"png-bytes").unwrap();
        assert_eq!(rel2, rel);
        assert_eq!(store.total_size(), 9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 非法相对路径一律拒绝() {
        let dir = fresh_dir("zap-clipstore-guard");
        let store = ImageStore::new(&dir);
        // 越界形态：父目录、绝对路径、盘符、分片超长、扩展名不符
        for bad in [
            "../evil.png",
            "..\\evil.png",
            "/abs/evil.png",
            "C:/evil.png",
            "01/short.png",
            "012/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.png",
            "01/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.gif",
            "01/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdeg.png",
            "",
        ] {
            assert!(store.abs(bad).is_none(), "非法路径应被拒：{bad}");
            assert!(store.read(bad).is_err(), "非法路径读应失败：{bad}");
            assert!(!store.exists(bad));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 孤儿清扫只删未被引用且过宽限期者() {
        let dir = fresh_dir("zap-clipstore-sweep");
        let store = ImageStore::new(&dir);
        // 两个文件：一个被引用、一个是孤儿
        let kept = store.put(HASH, b"kept").unwrap();
        let orphan_hash = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        let orphan = store.put(orphan_hash, b"orphan").unwrap();

        let mut refs = HashSet::new();
        refs.insert(kept.clone());
        // now 取真实时间 + 2 小时：两个文件都越过 1 小时宽限期
        let now = now_ms() + 2 * 60 * 60 * 1000;
        let removed = store.sweep(&refs, now);
        assert_eq!(removed, 1, "只删孤儿");
        assert!(store.exists(&kept), "被引用的必须留下");
        assert!(!store.exists(&orphan), "孤儿应被删");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 宽限期内的新文件不删() {
        let dir = fresh_dir("zap-clipstore-grace");
        let store = ImageStore::new(&dir);
        let rel = store.put(HASH, b"fresh").unwrap();
        // now 与文件 mtime 同刻 → 未过宽限期
        let now = now_ms();
        let removed = store.sweep(&HashSet::new(), now);
        assert_eq!(removed, 0, "宽限期内不删");
        assert!(store.exists(&rel));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
