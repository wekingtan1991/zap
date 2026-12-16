//! 运行诊断：GUI 应用的 stderr 不可见，关键路径（密码焚除/剪贴板防护）落盘到
//! `<app_data_dir>/zap.log`，便于线上问题定位。日志失败必须静默——诊断不能影响主流程。

use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

static LOG_PATH: OnceLock<std::path::PathBuf> = OnceLock::new();

// ---- 性能采样（#21）----
// 搜索是每击键路径，不能每次落盘：默认 1/10 采样，慢请求另有阈值保底。
// 计时只用局部 Instant；采样只读原子量；落盘经有界队列交给专用线程——
// 热路径不取任何业务锁，也不做文件 IO。
/// 采样率：0 = 关闭（只保留慢请求保底），1 = 全量，N = 1/N
static PERF_SAMPLE: AtomicU32 = AtomicU32::new(10);
/// 慢请求阈值（毫秒）：超过即落一行，不受采样率影响（仍受 1s 节流）
static PERF_SLOW_MS: AtomicU64 = AtomicU64::new(100);
static PERF_SEQ: AtomicU64 = AtomicU64::new(0);
static PERF_LAST_SLOW_MS: AtomicU64 = AtomicU64::new(0);
static PERF_REQ: AtomicU64 = AtomicU64::new(0);
/// perf 行异步落盘队列：Windows 上 open/close 单次约 300µs，直接写在击键
/// 路径上会把采样开销放大到毫秒级；热路径只做一次有界入队（满则丢弃），
/// 由专用线程串行写盘。诊断不得阻塞搜索，也不得因磁盘抖动改变搜索时延
static PERF_TX: OnceLock<std::sync::mpsc::SyncSender<String>> = OnceLock::new();

/// setup 中调用一次，指向 app_data_dir/zap.log
pub fn init(path: std::path::PathBuf) {
    let _ = LOG_PATH.set(path);
    // perf 写线程：有界队列 + try_send，满即丢弃（诊断让位于主流程）
    let (tx, rx) = std::sync::mpsc::sync_channel::<String>(1024);
    if std::thread::Builder::new()
        .name("zap-perf-log".to_string())
        .spawn(move || {
            while let Ok(msg) = rx.recv() {
                write_line(&msg);
            }
        })
        .is_ok()
    {
        let _ = PERF_TX.set(tx);
    }
    // 环境变量覆盖采样口径（临时全量采样：ZAP_PERF_SAMPLE=1；关闭：=0）
    if let Some(n) = std::env::var("ZAP_PERF_SAMPLE")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
    {
        PERF_SAMPLE.store(n.min(1000), Ordering::Relaxed);
    }
    if let Some(ms) = std::env::var("ZAP_PERF_SLOW_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        PERF_SLOW_MS.store(ms, Ordering::Relaxed);
    }
}

/// 追加一行日志（时间戳为 Unix 毫秒）。超过 1MB 时轮转为 .old（只保留一代），
/// 轮转与其他写入方的竞争一律忽略失败——诊断不能影响主流程。
pub fn log(msg: &str) {
    write_line(msg);
}

/// 错误日志：zap.log 落盘（[E] 前缀，远程排障可 grep）+ stderr 双写
/// （debug 构建终端可见；release 的 windows_subsystem 下 stderr 无处去，
/// 文件是唯一留痕）。迁移自散装 eprintln（评审 P1-10）
pub fn log_err(msg: &str) {
    eprintln!("zap: {msg}");
    write_line(&format!("[E] {msg}"));
}

/// 警告日志：同 log_err 但语义为可恢复异常
pub fn log_warn(msg: &str) {
    eprintln!("zap: {msg}");
    write_line(&format!("[W] {msg}"));
}

// ---- perf 采样与格式化（#21）----

/// 纯函数形式的采样判定（单测直接覆盖，不依赖全局计数）：
/// rate=1 全量、rate=0 关闭采样；超过 slow_ms 的请求无论采样率都算命中
fn sample_hit(rate: u32, seq: u64, total_ms: f64, slow_ms: u64) -> bool {
    let picked = match rate {
        0 => false,
        1 => true,
        n => seq.is_multiple_of(u64::from(n)),
    };
    picked || total_ms >= slow_ms as f64
}

/// 本次 perf 行是否落盘。total_ms 已知后调用——慢请求保底要它做判据。
/// 慢请求额外节流到 1s 一行：files 超时 250ms 这类"每次都慢"的源若每击键
/// 都写盘，日志会被放大，反而丢失有效信号
pub fn perf_wanted(total_ms: f64) -> bool {
    let rate = PERF_SAMPLE.load(Ordering::Relaxed);
    // 全量采样不节流：P95 测量要求每次搜索都有一行
    if rate == 1 {
        return true;
    }
    let slow_ms = PERF_SLOW_MS.load(Ordering::Relaxed);
    let seq = PERF_SEQ.fetch_add(1, Ordering::Relaxed);
    if sample_hit(rate, seq, total_ms, slow_ms) {
        if total_ms < slow_ms as f64 {
            return true;
        }
        return throttle_slow();
    }
    false
}

fn throttle_slow() -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = PERF_LAST_SLOW_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 1000 {
        return false;
    }
    PERF_LAST_SLOW_MS
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
}

/// 一次搜索的诊断行：字段固定、Tab 分隔、无空格，可直接 grep。
/// 只记 query 长度不记原文——日志不得含剪贴板内容/密码/路径
pub struct SearchPerf<'a> {
    pub req: u64,
    pub qlen: usize,
    pub total_ms: f64,
    pub probe_ms: f64,
    pub join_ms: f64,
    pub clip_wait_ms: f64,
    pub clip_hold_ms: f64,
    /// 按注册序的 (源 id, 执行耗时)；needs_conn 源的锁等待另由
    /// clip_wait_ms 汇总，单源明细不重复记
    pub sources: &'a [(&'a str, f64)],
}

/// 格式化 `perf\tsearch\t...` 行（单测锁定字段与顺序）。
/// 核心源固定字段（apps/files/winsys/clipboard/recent）缺失时记 0，
/// 保证 grep 同一字段时每行都在
pub fn format_search_perf(p: &SearchPerf<'_>) -> String {
    let get = |id: &str| {
        p.sources
            .iter()
            .find(|(s, _)| *s == id)
            .map(|(_, ms)| *ms)
            .unwrap_or(0.0)
    };
    let (slowest, slowest_ms) =
        p.sources.iter().fold(
            ("", 0.0_f64),
            |acc, (id, ms)| {
                if *ms > acc.1 { (id, *ms) } else { acc }
            },
        );
    let detail = p
        .sources
        .iter()
        .map(|(id, ms)| format!("{id}:{ms:.2}"))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "perf\tsearch\treq={}\tqlen={}\ttotal_ms={:.2}\tprobe_ms={:.2}\tjoin_ms={:.2}\t\
         clip_wait_ms={:.2}\tclip_hold_ms={:.2}\tsrc_n={}\tslowest={}\tslowest_ms={:.2}\t\
         apps_ms={:.2}\tfiles_ms={:.2}\twinsys_ms={:.2}\tclipboard_ms={:.2}\trecent_ms={:.2}\t\
         src={}",
        p.req,
        p.qlen,
        p.total_ms,
        p.probe_ms,
        p.join_ms,
        p.clip_wait_ms,
        p.clip_hold_ms,
        p.sources.len(),
        if slowest.is_empty() { "-" } else { slowest },
        slowest_ms,
        get("apps"),
        get("files"),
        get("winsys"),
        get("clipboard"),
        get("recent"),
        detail
    )
}

/// 搜索诊断行：采样命中才格式化（格式化本身有分配，不能每击键做）
pub fn log_search_perf(p: &SearchPerf<'_>) {
    if perf_wanted(p.total_ms) {
        log_perf(&format_search_perf(p));
    }
}

/// perf 行异步落盘：热路径只做一次有界入队；队列未起或写线程已退出时
/// 退回同步写（init 前的极早期调用不丢）
fn log_perf(msg: &str) {
    if let Some(tx) = PERF_TX.get() {
        match tx.try_send(msg.to_string()) {
            Ok(_) => return,
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {}
            Err(std::sync::mpsc::TrySendError::Full(_)) => return,
        }
    }
    write_line(msg);
}

/// 后台阶段行（索引刷新/窗口快照/COM 枚举）：字段少，统一走这里。
/// total_ms 同时作为慢请求保底判据，慢阶段不会被采样率漏掉
pub fn log_stage(scope: &str, total_ms: f64, fields: &[(&str, String)]) {
    if !perf_wanted(total_ms) {
        return;
    }
    let mut line = format!("perf\t{scope}\ttotal_ms={total_ms:.2}");
    for (k, v) in fields {
        line.push('\t');
        line.push_str(k);
        line.push('=');
        line.push_str(v);
    }
    log_perf(&line);
}

/// 搜索请求号（进程内自增）：同一次搜索的各段共用，便于对照
pub fn next_req() -> u64 {
    PERF_REQ.fetch_add(1, Ordering::Relaxed) + 1
}

fn write_line(msg: &str) {
    let Some(path) = LOG_PATH.get() else {
        return;
    };
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len() > 1_000_000
    {
        let old = path.with_extension("log.old");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(path, &old);
    }
    let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let _ = writeln!(f, "{ms}\t{msg}");
}

/// panic hook 专用：init 后落 zap.log；init 前的极早期崩溃落临时目录
/// zap-panic.log 兜底（release 的 windows_subsystem 连 stderr 都不可见，
/// 早期死因也要有痕）。全程不持锁、失败静默——hook 里再 panic 在
/// panic="abort" 下直接终止，连这一行都不会有。
pub fn log_panic(msg: &str) {
    if LOG_PATH.get().is_some() {
        log(msg);
        return;
    }
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = std::env::temp_dir().join("zap-panic.log");
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| writeln!(f, "{ms}\t{msg}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 日志落盘可读回() {
        let dir = std::env::temp_dir().join(format!("zap-diag-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("zap.log");
        let _ = std::fs::remove_file(&path);
        init(path.clone());
        log("第一行");
        log("第二行");
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("第一行") && content.contains("第二行"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 采样判定覆盖全量关闭与超阈值() {
        // 1 = 全量；0 = 关闭采样；N = 每 N 次命中
        assert!(sample_hit(1, 12345, 0.0, 100));
        assert!(!sample_hit(0, 0, 50.0, 100));
        assert!(sample_hit(0, 0, 150.0, 100), "慢请求不受采样率影响");
        assert!(sample_hit(10, 0, 0.0, 100));
        assert!(!sample_hit(10, 1, 0.0, 100));
        assert!(sample_hit(10, 20, 0.0, 100));
    }

    #[test]
    fn 搜索诊断行字段固定且不含原文() {
        let sources = [("apps", 0.71), ("files", 250.0), ("winsys", 1.2)];
        let line = format_search_perf(&SearchPerf {
            req: 7,
            qlen: 3,
            total_ms: 12.34,
            probe_ms: 0.1,
            join_ms: 0.5,
            clip_wait_ms: 0.02,
            clip_hold_ms: 0.8,
            sources: &sources,
        });
        assert!(line.starts_with("perf\tsearch\treq=7\tqlen=3\ttotal_ms=12.34"));
        assert!(line.contains("\tprobe_ms=0.10\tjoin_ms=0.50\t"));
        assert!(line.contains("\tclip_wait_ms=0.02\tclip_hold_ms=0.80\t"));
        assert!(line.contains("\tsrc_n=3\tslowest=files\tslowest_ms=250.00\t"));
        // 核心源固定字段缺失时记 0，保证每行 grep 都在
        assert!(line.contains("\tapps_ms=0.71\tfiles_ms=250.00\twinsys_ms=1.20\t"));
        assert!(line.contains("\tclipboard_ms=0.00\trecent_ms=0.00\t"));
        assert!(line.ends_with("\tsrc=apps:0.71,files:250.00,winsys:1.20"));
        assert!(
            !line.contains('\n') && !line.contains(' '),
            "一行一条且无空格"
        );
    }

    /// 手动实测采样开销（不进常规 CI：#21 验收要「P95 退化 < 1%」的分子）。
    /// 跑法：cargo test --lib perf_落盘开销实测 -- --ignored --nocapture
    #[test]
    #[ignore = "手动实测：格式化与落盘单行开销"]
    fn perf_落盘开销实测() {
        let dir = std::env::temp_dir().join(format!("zap-perf-cost-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("zap.log");
        let _ = std::fs::remove_file(&path);
        init(path);
        let sources: Vec<(&str, f64)> = vec![
            ("json-tools", 0.02),
            ("text-tools", 0.02),
            ("ports", 0.01),
            ("stage", 0.01),
            ("apps", 0.3),
            ("files", 250.0),
            ("winsys", 2.0),
            ("clipboard", 0.3),
            ("recent", 0.01),
            ("settings", 0.1),
            ("shortcuts", 0.0),
            ("web", 0.01),
        ];
        let p = SearchPerf {
            req: 1,
            qlen: 4,
            total_ms: 252.5,
            probe_ms: 0.01,
            join_ms: 250.0,
            clip_wait_ms: 0.02,
            clip_hold_ms: 0.6,
            sources: &sources,
        };
        let n = 500;
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(format_search_perf(&p));
        }
        let fmt_us = t.elapsed().as_secs_f64() * 1e6 / n as f64;
        let line = format_search_perf(&p);
        // 热路径：只入队（写线程异步落盘）
        let t = std::time::Instant::now();
        for _ in 0..n {
            log_perf(&line);
        }
        let enqueue_us = t.elapsed().as_secs_f64() * 1e6 / n as f64;
        std::thread::sleep(std::time::Duration::from_millis(300));
        // 对照：同步写盘（init 前/写线程退出时的退路）
        let t = std::time::Instant::now();
        for _ in 0..n {
            write_line(&line);
        }
        let write_us = t.elapsed().as_secs_f64() * 1e6 / n as f64;
        println!(
            "perf 格式化 {fmt_us:.2}µs/行，入队 {enqueue_us:.2}µs/行，直接落盘 {write_us:.2}µs/行（n={n}）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
