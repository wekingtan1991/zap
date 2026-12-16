//! 开始菜单目录监听（#23）：ReadDirectoryChangesW + 可停止/重连的通用监听循环。
//! 只负责「有变化」信号，不解析变更明细——具体增量对账由 AppIndex 在去抖后
//! 重走开始菜单目录完成（目录树小、语义与全量一致，避免自写 .lnk diff）。
//! 监听失败/断开不计静默停摆：unhealthy 计数置位后由调度器退化到低频对账，
//! 本循环按固定间隔重试打开目录，恢复后自动清零。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{HRESULT, PCWSTR};

use super::util::wide;

/// 文件变更去抖（尾沿合并窗口）：一次安装/卸载可能连续触发多个目录事件
pub(crate) const WATCH_DEBOUNCE: Duration = Duration::from_millis(300);
/// 监听不健康时的开始菜单增量兜底间隔
pub(crate) const FALLBACK_RECONCILE_INTERVAL: Duration = Duration::from_secs(10);
/// AppsFolder COM 枚举 + 开始菜单的全量兜底间隔（低频，5 分钟）
pub(crate) const FULL_REFRESH_INTERVAL: Duration = Duration::from_secs(300);
/// 监听打开/读取失败后的重连间隔
pub(crate) const WATCH_RETRY: Duration = Duration::from_secs(2);
/// 单次等待事件的上限：保证停止标志最迟在该时延内被看到
pub(crate) const WATCH_WAIT_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitOutcome {
    Changed,
    Timeout,
}

pub(crate) trait RootWatcher {
    /// 等待一次目录变化或超时；Err 表示监听不可用（调用方将重建实例）
    fn wait(&mut self, timeout: Duration) -> Result<WaitOutcome, String>;
}

/// 监听一个开始菜单根目录：打开失败/等待失败标记不健康并按重试间隔重连，
/// 恢复后清除标记；stop 置位后退出并清理线程 HOLD 的句柄（RdcwWatcher Drop）。
pub(crate) fn watch_root(
    root: PathBuf,
    stop: Arc<AtomicBool>,
    unhealthy: Arc<AtomicUsize>,
    retry_interval: Duration,
    wait_timeout: Duration,
    on_changed: impl FnMut(),
) {
    watch_loop(
        || RdcwWatcher::open(&root),
        stop,
        unhealthy,
        retry_interval,
        wait_timeout,
        on_changed,
    );
}

/// 可测试的监听循环：open 闭包注入真实/伪造 watcher，逻辑与线程无关
pub(crate) fn watch_loop<W: RootWatcher>(
    mut open: impl FnMut() -> Result<W, String>,
    stop: Arc<AtomicBool>,
    unhealthy: Arc<AtomicUsize>,
    retry_interval: Duration,
    wait_timeout: Duration,
    mut on_changed: impl FnMut(),
) {
    let mut marked = false;
    let mut watcher: Option<W> = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if watcher.is_none() {
            match open() {
                Ok(w) => {
                    if marked {
                        unhealthy.fetch_sub(1, Ordering::SeqCst);
                        marked = false;
                    }
                    watcher = Some(w);
                }
                Err(e) => {
                    if !marked {
                        unhealthy.fetch_add(1, Ordering::SeqCst);
                        marked = true;
                        super::diag::log_warn(&format!(
                            "appwatch\t打开开始菜单目录失败，{}ms 后重试（退化到低频对账）：{e}",
                            retry_interval.as_millis()
                        ));
                    }
                    sleep_stoppable(&stop, retry_interval);
                    continue;
                }
            }
        }
        let Some(w) = watcher.as_mut() else { continue };
        match w.wait(wait_timeout) {
            Ok(WaitOutcome::Changed) => on_changed(),
            Ok(WaitOutcome::Timeout) => {}
            Err(e) => {
                if !marked {
                    unhealthy.fetch_add(1, Ordering::SeqCst);
                    marked = true;
                    super::diag::log_warn(&format!(
                        "appwatch\t目录监听读取失败，{}ms 后重连（退化到低频对账）：{e}",
                        retry_interval.as_millis()
                    ));
                }
                // 释放旧句柄（Drop 取消未完成 I/O 并关闭），重连前退避
                watcher = None;
                sleep_stoppable(&stop, retry_interval);
            }
        }
    }
    if marked {
        unhealthy.fetch_sub(1, Ordering::SeqCst);
    }
}

fn sleep_stoppable(stop: &AtomicBool, dur: Duration) {
    let deadline = Instant::now() + dur;
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(10)));
    }
}

/// ReadDirectoryChangesW 监听器：overlapped + 事件实现可超时等待。
/// 句柄含裸指针非 Send，实例只在监听线程内创建/使用/释放。
struct RdcwWatcher {
    dir: HANDLE,
    event: HANDLE,
    /// OVERLAPPED 地址必须稳定：Box 固定堆地址（不可随结构移动）
    overlapped: Box<OVERLAPPED>,
    /// 16KB 对齐缓冲区（u64 对齐满足 FILE_NOTIFY_INFORMATION 的 DWORD 对齐）
    buffer: Box<[u64]>,
    pending: bool,
}

impl RdcwWatcher {
    fn open(root: &Path) -> Result<Self, String> {
        let path = wide(&root.to_string_lossy());
        unsafe {
            let dir = CreateFileW(
                PCWSTR(path.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                None,
            )
            .map_err(|e| format!("CreateFileW 失败：{e}"))?;
            let event = match CreateEventW(None, false, false, PCWSTR::null()) {
                Ok(h) => h,
                Err(e) => {
                    let _ = CloseHandle(dir);
                    return Err(format!("CreateEventW 失败：{e}"));
                }
            };
            let mut overlapped = Box::new(OVERLAPPED::default());
            overlapped.hEvent = event;
            Ok(Self {
                dir,
                event,
                overlapped,
                buffer: vec![0u64; 2048].into_boxed_slice(),
                pending: false,
            })
        }
    }

    fn reset_overlapped(&mut self) {
        let ov = &mut *self.overlapped;
        ov.Internal = 0;
        ov.InternalHigh = 0;
        ov.Anonymous = Default::default();
        ov.hEvent = self.event;
    }

    fn wait_pending(&mut self, timeout: Duration) -> Result<WaitOutcome, String> {
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        unsafe {
            let r = WaitForSingleObject(self.event, ms);
            if r == WAIT_TIMEOUT {
                return Ok(WaitOutcome::Timeout);
            }
            if r != WAIT_OBJECT_0 {
                return Err(format!("WaitForSingleObject 失败：{r:?}"));
            }
            let mut transferred = 0u32;
            let res = GetOverlappedResult(self.dir, &*self.overlapped, &mut transferred, false);
            self.pending = false;
            match res {
                Ok(()) => Ok(WaitOutcome::Changed),
                // 通知缓冲区溢出：有变化但明细丢失，按「有变化」触发对账
                Err(e) if is_win32(&e, ERROR_NOTIFY_ENUM_DIR) => Ok(WaitOutcome::Changed),
                Err(e) => Err(format!("GetOverlappedResult 失败：{e}")),
            }
        }
    }
}

impl RootWatcher for RdcwWatcher {
    fn wait(&mut self, timeout: Duration) -> Result<WaitOutcome, String> {
        if self.pending {
            return self.wait_pending(timeout);
        }
        self.reset_overlapped();
        unsafe {
            let res = ReadDirectoryChangesW(
                self.dir,
                self.buffer.as_mut_ptr().cast(),
                (self.buffer.len() * std::mem::size_of::<u64>()) as u32,
                true,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_CREATION,
                None,
                Some(&mut *self.overlapped),
                None,
            );
            match res {
                // 异步调用返回非零仅表示请求已成功排队（MSDN ReadDirectoryChangesW），
                // 不代表目录已有变化；完成后由事件 + GetOverlappedResult 通知。
                // 旧实现把 Ok(()) 当作「同步完成→有变化」，静置目录也会不停返回
                // Changed：监听线程空转占满 CPU、对账风暴、内核通知缓冲耗尽
                Ok(()) => {
                    self.pending = true;
                    self.wait_pending(timeout)
                }
                Err(e) if is_win32(&e, ERROR_IO_PENDING) => {
                    self.pending = true;
                    self.wait_pending(timeout)
                }
                Err(e) => Err(format!("ReadDirectoryChangesW 失败：{e}")),
            }
        }
    }
}

impl Drop for RdcwWatcher {
    fn drop(&mut self) {
        unsafe {
            if self.pending {
                // 取消未完成 I/O 并等内核完成取消，避免句柄/栈上 OVERLAPPED 悬空
                let _ = CancelIoEx(self.dir, Some(&*self.overlapped));
                let mut transferred = 0u32;
                let _ = GetOverlappedResult(self.dir, &*self.overlapped, &mut transferred, true);
                self.pending = false;
            }
            if !self.event.is_invalid() {
                let _ = CloseHandle(self.event);
            }
            if !self.dir.is_invalid() {
                let _ = CloseHandle(self.dir);
            }
        }
    }
}

fn is_win32(e: &windows::core::Error, code: windows::Win32::Foundation::WIN32_ERROR) -> bool {
    e.code() == HRESULT::from_win32(code.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::fs;
    use std::sync::Mutex;
    use std::sync::mpsc;

    struct FakeWatcher {
        script: Arc<Mutex<VecDeque<Result<WaitOutcome, String>>>>,
    }

    impl RootWatcher for FakeWatcher {
        fn wait(&mut self, _timeout: Duration) -> Result<WaitOutcome, String> {
            self.script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(WaitOutcome::Timeout))
        }
    }

    /// 伪造监听：失败 → 重连 → 收到变化后停止，期间不健康标记正确置位/清零
    #[test]
    fn 监听失败重连与变化回调() {
        let script: Arc<Mutex<VecDeque<Result<WaitOutcome, String>>>> =
            Arc::new(Mutex::new(VecDeque::from([
                Err("模拟监听断开".to_string()),
                Ok(WaitOutcome::Changed),
            ])));
        let stop = Arc::new(AtomicBool::new(false));
        let unhealthy = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let opens = Arc::new(AtomicUsize::new(0));
        let opens_t = opens.clone();
        let script_t = script.clone();
        let stop_t = stop.clone();
        let unhealthy_t = unhealthy.clone();
        let stop_cb = stop.clone();
        let handle = std::thread::spawn(move || {
            watch_loop(
                || {
                    opens_t.fetch_add(1, Ordering::SeqCst);
                    Ok(FakeWatcher {
                        script: script_t.clone(),
                    })
                },
                stop_t,
                unhealthy_t,
                Duration::from_millis(5),
                Duration::from_millis(5),
                move || {
                    let _ = tx.send(());
                    stop_cb.store(true, Ordering::SeqCst);
                },
            );
        });
        rx.recv_timeout(Duration::from_secs(2))
            .expect("应收到目录变化回调");
        handle.join().unwrap();
        assert!(
            opens.load(Ordering::SeqCst) >= 2,
            "断开后应重连（重新 open）"
        );
        assert_eq!(
            unhealthy.load(Ordering::SeqCst),
            0,
            "退出时应清掉不健康标记"
        );
    }

    /// 打开持续失败：不健康标记置位（供调度器退化兜底），stop 后清理并退出
    #[test]
    fn 监听打开失败置位不健康且可停止() {
        let stop = Arc::new(AtomicBool::new(false));
        let unhealthy = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let stop_t = stop.clone();
        let unhealthy_t = unhealthy.clone();
        let opens = Arc::new(AtomicUsize::new(0));
        let opens_t = opens.clone();
        let handle = std::thread::spawn(move || {
            let sent = std::sync::atomic::AtomicBool::new(false);
            watch_loop::<FakeWatcher>(
                || {
                    opens_t.fetch_add(1, Ordering::SeqCst);
                    if !sent.swap(true, Ordering::SeqCst) {
                        let _ = tx.send(());
                    }
                    Err("模拟打开失败".to_string())
                },
                stop_t,
                unhealthy_t,
                Duration::from_millis(5),
                Duration::from_millis(5),
                || {},
            );
        });
        rx.recv_timeout(Duration::from_secs(2))
            .expect("应报告打开失败");
        // open 闭包内先发信号再返回 Err，不健康置位发生在 watch_loop 收到 Err 之后
        let deadline = Instant::now() + Duration::from_secs(2);
        while unhealthy.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "打开失败后应置位不健康标记");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(unhealthy.load(Ordering::SeqCst), 1);
        assert!(opens.load(Ordering::SeqCst) >= 1);
        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap();
        assert_eq!(unhealthy.load(Ordering::SeqCst), 0);
    }

    /// 真实 RDCW：临时目录新建文件应触发变化；stop 后线程退出
    #[test]
    fn 真实目录监听捕获新增文件并可停止() {
        let dir = std::env::temp_dir().join(format!(
            "zap_appwatch_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let unhealthy = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let stop_t = stop.clone();
        let unhealthy_t = unhealthy.clone();
        let root = dir.clone();
        let handle = std::thread::spawn(move || {
            watch_root(
                root,
                stop_t,
                unhealthy_t,
                Duration::from_millis(50),
                Duration::from_millis(100),
                move || {
                    let _ = tx.send(());
                },
            );
        });
        // 给监听线程留出打开目录的时间（RDCW 打开前发生的变化不会被捕获）
        std::thread::sleep(Duration::from_millis(150));
        fs::write(dir.join("新装应用.lnk"), b"x").unwrap();
        rx.recv_timeout(Duration::from_secs(3))
            .expect("应捕获到临时目录新增文件");
        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap();
        assert_eq!(unhealthy.load(Ordering::SeqCst), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 静置目录不应报告变化，写入文件后仍应正常触发
    /// （回归：RDCW 异步调用返回非零仅表示已排队，曾被误判为同步完成→Changed 风暴）
    #[test]
    fn 真实目录静置不产生伪事件() {
        let dir = std::env::temp_dir().join(format!(
            "zap_appwatch_idle_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let unhealthy = Arc::new(AtomicUsize::new(0));
        let hits = Arc::new(AtomicUsize::new(0));
        let stop_t = stop.clone();
        let unhealthy_t = unhealthy.clone();
        let hits_t = hits.clone();
        let root = dir.clone();
        let handle = std::thread::spawn(move || {
            watch_root(
                root,
                stop_t,
                unhealthy_t,
                Duration::from_millis(50),
                Duration::from_millis(50),
                move || {
                    hits_t.fetch_add(1, Ordering::SeqCst);
                },
            );
        });
        // 覆盖多个等待周期：旧实现会在这段时间刷出成百上千次伪事件
        std::thread::sleep(Duration::from_millis(400));
        let idle_hits = hits.load(Ordering::SeqCst);
        assert_eq!(
            idle_hits, 0,
            "静置目录不应产生伪 Changed（实际 {idle_hits} 次）"
        );
        // 真变化仍需被捕获
        fs::write(dir.join("新装应用.lnk"), b"x").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while hits.load(Ordering::SeqCst) == idle_hits {
            assert!(Instant::now() < deadline, "真变化应触发 Changed");
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap();
        assert_eq!(unhealthy.load(Ordering::SeqCst), 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
