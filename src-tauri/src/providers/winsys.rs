//! 窗口切换器：后台线程周期枚举可见顶级窗口，搜索只读快照

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock, RwLock, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetWindowLongW, GetWindowTextW, IsHungAppWindow, IsWindowVisible,
    WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;

use super::SearchItem;

/// 后台快照刷新周期：窗口变化最多滞后一轮
const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(1500);
/// 整轮枚举预算（#24）：耗尽后停止继续探查；已有快照保留旧快照，
/// 首份快照未成则保留已完成的 partial
const ENUM_BUDGET: Duration = Duration::from_millis(80);
/// 单窗口探查预算（#24）：传给单窗口探查的上限
const WINDOW_BUDGET: Duration = Duration::from_millis(20);

/// 窗口快照单元：后台线程短写锁换 Arc，搜索侧短读锁克隆 Arc；
/// 枚举全程不持锁——枚举再慢也只拖住后台刷新线程自己
struct SnapshotCell {
    snap: RwLock<Option<Arc<Vec<WinEntry>>>>,
    /// 自上次发布以来搜索侧读快照的最大锁等待（微秒），随 perf winsys 带出
    read_wait_max_us: AtomicU64,
}

impl SnapshotCell {
    fn new() -> Self {
        Self {
            snap: RwLock::new(None),
            read_wait_max_us: AtomicU64::new(0),
        }
    }

    fn current_len(&self) -> Option<usize> {
        self.snap
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|v| v.len())
    }

    fn read(&self) -> Option<Arc<Vec<WinEntry>>> {
        let at = Instant::now();
        let snap = self.snap.read().unwrap_or_else(|e| e.into_inner()).clone();
        let wait_us = at.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        let mut cur = self.read_wait_max_us.load(Ordering::Relaxed);
        while wait_us > cur {
            match self.read_wait_max_us.compare_exchange_weak(
                cur,
                wait_us,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        snap
    }

    /// 发布新快照：只做 Arc 换指针（微秒级），返回 (换锁耗时 ms, 期间读锁最大等待 µs)
    fn publish(&self, entries: Arc<Vec<WinEntry>>) -> (f64, u64) {
        let at = Instant::now();
        *self.snap.write().unwrap_or_else(|e| e.into_inner()) = Some(entries);
        let swap_ms = at.elapsed().as_secs_f64() * 1000.0;
        let read_wait_us = self.read_wait_max_us.swap(0, Ordering::Relaxed);
        (swap_ms, read_wait_us)
    }
}

static SNAPSHOT: LazyLock<SnapshotCell> = LazyLock::new(SnapshotCell::new);
static STARTED: AtomicBool = AtomicBool::new(false);
/// 停机通道：无消费者，仅用于测试内 stop 信号；生产线程随进程退出
static STOP_TX: OnceLock<mpsc::Sender<()>> = OnceLock::new();

#[derive(Clone)]
pub struct WinEntry {
    pub hwnd: isize,
    pub title: String,
    pub process: String,
    /// "标题 进程名" 的匹配形态（小写/拼音），枚举时算一次
    forms: super::MatchForms,
}

/// 后台快照线程入口（#24）：启动即产首份快照，之后周期刷新；幂等
pub fn warm() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let (tx, rx) = mpsc::channel::<()>();
    let spawned = std::thread::Builder::new()
        .name("zap-winsys".into())
        .spawn(move || snapshot_loop(&rx, SNAPSHOT_INTERVAL, real_refresh));
    match spawned {
        Ok(_) => {
            let _ = STOP_TX.set(tx);
        }
        Err(e) => {
            STARTED.store(false, Ordering::SeqCst);
            super::diag::log_warn(&format!(
                "win snapshot\t后台线程启动失败，窗口源暂不可用：{e}"
            ));
        }
    }
}

/// 周期刷新循环：立即刷新一次，此后每轮刷新结束都至少等待 interval 再进入
/// 下一轮；收到停止信号或发送端释放即退出（测试用独立通道驱动，生产常驻
/// 至进程退出）。
/// 刷新耗时超过 interval 时也必须休眠——否则慢枚举（EnumWindows/探针被系统
/// 拖慢）会退化成零间隔死循环：持续占满 CPU 并反复抢桌面锁，把整机拖垮
fn snapshot_loop<F: FnMut()>(stop_rx: &mpsc::Receiver<()>, interval: Duration, mut refresh: F) {
    loop {
        refresh();
        match stop_rx.recv_timeout(interval) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// 单窗口探查结果：Skip 不计入诊断（不可见/工具窗/空标题等），
/// Unresponsive 计入 skipped（无响应/窗口级超时）
enum ProbeOutcome {
    Entry(WinEntry),
    Skip,
    Unresponsive,
}

struct EnumResult {
    entries: Vec<WinEntry>,
    skipped: usize,
    budget_hit: bool,
}

/// 有界枚举核心（可注入句柄列表/时钟/单窗口探查）：整轮与单窗口双重预算。
/// 逐窗口探查前检查整轮 deadline，传入 min(单窗口预算, 剩余预算)；探查耗时
/// 超出该窗口预算则丢弃结果按跳过处理且不重试。预算在还有未处理句柄时耗尽
/// → budget_hit，已完成条目留在 entries 供调用方决定发布 partial 或回退旧快照
fn collect_bounded<N, P>(
    handles: &[isize],
    budget: Duration,
    per_window: Duration,
    now: N,
    mut probe: P,
) -> EnumResult
where
    N: Fn() -> Instant,
    P: FnMut(isize, Duration) -> ProbeOutcome,
{
    let deadline = now() + budget;
    let mut result = EnumResult {
        entries: Vec::new(),
        skipped: 0,
        budget_hit: false,
    };
    for (idx, &hwnd) in handles.iter().enumerate() {
        let t = now();
        if t >= deadline {
            result.budget_hit = true;
            break;
        }
        let timeout = deadline.saturating_duration_since(t).min(per_window);
        let probe_at = now();
        let outcome = probe(hwnd, timeout);
        let elapsed = now().saturating_duration_since(probe_at);
        if elapsed > timeout {
            result.skipped += 1;
        } else {
            match outcome {
                ProbeOutcome::Entry(entry) => result.entries.push(entry),
                ProbeOutcome::Skip => {}
                ProbeOutcome::Unresponsive => result.skipped += 1,
            }
        }
        if idx + 1 < handles.len() && now() >= deadline {
            result.budget_hit = true;
            break;
        }
    }
    result
}

#[derive(Debug)]
struct RefreshReport {
    windows: usize,
    fresh: usize,
    skipped: usize,
    budget_hit: bool,
    kept_old: bool,
    swap_ms: f64,
    read_wait_us: u64,
    total_ms: f64,
}

fn ms_since(started: Instant, now: Instant) -> f64 {
    now.saturating_duration_since(started).as_secs_f64() * 1000.0
}

/// 刷新一轮快照并按预算语义发布：预算未耗尽 → 发布本轮完整结果；
/// 预算耗尽且已有快照 → 保留旧快照（kept_old）；尚无旧快照 → 发布已完成的
/// partial（一个也没探到则不发布，下轮重试）
fn refresh_once<N, P>(
    cell: &SnapshotCell,
    handles: &[isize],
    budget: Duration,
    per_window: Duration,
    now: N,
    probe: P,
) -> RefreshReport
where
    N: Fn() -> Instant,
    P: FnMut(isize, Duration) -> ProbeOutcome,
{
    let started = now();
    let old_len = cell.current_len();
    let mut result = collect_bounded(handles, budget, per_window, &now, probe);
    let fresh = result.entries.len();
    let keep_old = result.budget_hit && old_len.is_some();
    let publish = if keep_old || (result.budget_hit && result.entries.is_empty()) {
        None
    } else {
        Some(std::mem::take(&mut result.entries))
    };
    let mut swap_ms = 0.0;
    let mut read_wait_us = 0;
    let windows = if let Some(entries) = publish {
        let len = entries.len();
        let (s, r) = cell.publish(Arc::new(entries));
        swap_ms = s;
        read_wait_us = r;
        len
    } else if keep_old {
        old_len.unwrap_or_default()
    } else {
        0
    };
    RefreshReport {
        windows,
        fresh,
        skipped: result.skipped,
        budget_hit: result.budget_hit,
        kept_old: keep_old,
        swap_ms,
        read_wait_us,
        total_ms: ms_since(started, now()),
    }
}

unsafe extern "system" fn collect_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let out = &mut *(lparam.0 as *mut Vec<isize>);
        out.push(hwnd.0 as isize);
    }
    true.into()
}

/// 只收集顶层窗口句柄，不在回调里做任何跨进程调用
fn collect_handles() -> Vec<isize> {
    let mut list: Vec<isize> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect_proc), LPARAM(&mut list as *mut _ as isize));
    }
    list
}

fn probe_hwnd(hwnd_val: isize, _timeout: Duration) -> ProbeOutcome {
    unsafe {
        let hwnd = HWND(hwnd_val as *mut core::ffi::c_void);
        if !IsWindowVisible(hwnd).as_bool() {
            return ProbeOutcome::Skip;
        }
        // 工具窗口（托盘浮层之类）跳过
        let exstyle = GetWindowLongW(hwnd, GWL_EXSTYLE);
        if (exstyle as u32 & WS_EX_TOOLWINDOW.0) != 0 {
            return ProbeOutcome::Skip;
        }
        // UWP 挂起窗口是 cloaked 状态，视觉上不存在，跳过
        let mut cloaked = 0u32;
        let is_cloaked = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0;
        if is_cloaked {
            return ProbeOutcome::Skip;
        }
        let pid = super::sysutil::hwnd_pid(hwnd);
        // 跳过自己：也避免对同进程窗口做任何消息读取
        if pid == Some(std::process::id()) {
            return ProbeOutcome::Skip;
        }
        // 无响应窗口跳过且不重试（IsHungAppWindow 只读挂起状态，不发消息）
        if IsHungAppWindow(hwnd).as_bool() {
            return ProbeOutcome::Unresponsive;
        }
        // 跨进程顶层窗口标题由内核缓存返回，不向目标线程发消息（MSDN 保证
        // 目标无响应时调用方不被拖住；实测 WndProc 阻塞时 1–5ms 返回）
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(hwnd, &mut buf);
        if n <= 0 {
            return ProbeOutcome::Skip;
        }
        let title = String::from_utf16_lossy(&buf[..(n as usize).min(buf.len())]);
        let process = pid
            .and_then(super::sysutil::process_stem_of_pid)
            .unwrap_or_default();
        let forms = super::MatchForms::new(&format!("{title} {process}"));
        ProbeOutcome::Entry(WinEntry {
            hwnd: hwnd_val,
            title,
            process,
            forms,
        })
    }
}

fn real_refresh() {
    let started = Instant::now();
    let handles = collect_handles();
    let budget = ENUM_BUDGET.saturating_sub(started.elapsed());
    let mut report = refresh_once(
        &SNAPSHOT,
        &handles,
        budget,
        WINDOW_BUDGET,
        Instant::now,
        probe_hwnd,
    );
    report.total_ms = ms_since(started, Instant::now());
    super::diag::log_stage(
        "winsys",
        report.total_ms,
        &[
            ("windows", report.windows.to_string()),
            ("fresh", report.fresh.to_string()),
            ("skipped", report.skipped.to_string()),
            ("budget_hit", u8::from(report.budget_hit).to_string()),
            ("kept_old", u8::from(report.kept_old).to_string()),
            ("swap_ms", format!("{:.3}", report.swap_ms)),
            ("read_wait_us", report.read_wait_us.to_string()),
        ],
    );
}

fn score_entries(entries: &[WinEntry], q_lower: &str, limit: usize) -> Vec<SearchItem> {
    let mut scored: Vec<(f32, &WinEntry)> = entries
        .iter()
        .filter_map(|e| e.forms.score(q_lower).map(|s| (s, e)))
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(limit);

    scored
        .into_iter()
        .enumerate()
        .map(|(i, (score, e))| SearchItem {
            id: format!("win:{:x}", e.hwnd),
            title: e.title.clone(),
            subtitle: e.process.clone(),
            kind: "win".into(),
            target: e.hwnd.to_string(),
            icon: None,
            icon_key: None,
            pinned: false,
            score: score * 0.55 - i as f32,
        })
        .collect()
}

fn search_cell(cell: &SnapshotCell, query: &str, limit: usize) -> Vec<SearchItem> {
    let q = query.trim().to_lowercase();
    match cell.read() {
        Some(entries) => score_entries(entries.as_slice(), &q, limit),
        None => Vec::new(),
    }
}

/// 搜索只读后台快照，不等待枚举完成；首份快照未就绪返回空
pub fn search(query: &str, limit: usize) -> Vec<SearchItem> {
    search_cell(&SNAPSHOT, query, limit)
}

/// 把窗口拉到前台（最小化则先还原）。热键触发时系统会授予前台切换权限。
pub fn activate(hwnd_val: isize) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };
    let hwnd = HWND(hwnd_val as *mut core::ffi::c_void);
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd).as_bool()
    }
}

/// 焦点交还呼出前的窗口并注入 Ctrl+V（剪贴板「选中即粘贴」）。
/// 面板刚隐藏时本进程尚在前台，有权指定下一个前台窗口；重试至多 ~600ms
/// 等目标窗口真正到前台，超时返回 false（调用方保持仅回填的行为）。
pub fn paste_to_prev(prev_hwnd: isize) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };
    let hwnd = HWND(prev_hwnd as *mut core::ffi::c_void);
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let deadline = Instant::now() + Duration::from_millis(600);
        loop {
            let _ = SetForegroundWindow(hwnd);
            if GetForegroundWindow() == hwnd {
                break;
            }
            if Instant::now() >= deadline {
                // 前台切换失败 = 仅回填未注入（2026-11-04 互验 V1 P3）：
                // 三个调用方都拿不到 app 句柄做用户反馈，在此单点留痕
                super::diag::log_warn("paste_to_prev\t前台切换超时，仅回填未注入 Ctrl+V");
                return false;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        send_ctrl_v()
    }
}

/// 扫描码注入 Ctrl+V：虚拟键事件在只认物理键序的应用里会丢，
/// 按扫描码下发 make/break 对（与真实键盘一致，本机调试经验）。
/// 返回是否全部事件注入成功（2026-11-04 P1）：SendInput 返回成功条数，
/// 被前台锁/权限层拦截时返回 0——调用方据实反馈，不再把失败当成功
fn send_ctrl_v() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, SendInput,
    };
    let key = |scan: u16, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: Default::default(),
                wScan: scan,
                dwFlags: if up {
                    KEYEVENTF_KEYUP | KEYEVENTF_SCANCODE
                } else {
                    KEYEVENTF_SCANCODE
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let inputs = [
        key(0x1D, false), // Left Ctrl down
        key(0x2F, false), // V down
        key(0x2F, true),  // V up
        key(0x1D, true),  // Left Ctrl up
    ];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    sent == inputs.len() as u32
}

/// 后台进程的前台切换兜底（drop 呼出面板专用）：SetForegroundWindow 受系统
/// 前台锁约束，zap 非前台时（drop 时刻前台是拖源应用）会被静默拒绝。注入
/// 一次 Alt 按下/抬起——系统向最近收到输入的进程授予前台指定权，键事件即
/// 刷新该归属——随后再设一次前台。失败方向 = 面板可见但无焦点，用户点一下
/// 即恢复，无损坏通路。若真机仍不凑效，备选弹药是 AttachThreadInput 与
/// 前台线程共享输入态
pub fn force_foreground(hwnd_val: isize) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_MENU, keybd_event,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };
    let hwnd = HWND(hwnd_val as *mut core::ffi::c_void);
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        // 扫描码 0x38 = 左 Alt，与真实键盘一致（本机调试经验：注入走扫描码）
        keybd_event(VK_MENU.0 as u8, 0x38, KEYBD_EVENT_FLAGS(0), 0);
        let ok = SetForegroundWindow(hwnd).as_bool();
        keybd_event(VK_MENU.0 as u8, 0x38, KEYEVENTF_KEYUP, 0);
        ok
    }
}

/// 窗口切换源插件适配。搜索时走窗口快照枚举（Win32 调用），
/// 保持 needs_conn = false：不得在 clip 锁内执行
pub struct WinsysPlugin;

impl super::plugin::Plugin for WinsysPlugin {
    fn id(&self) -> &'static str {
        "winsys"
    }
    /// #21 基线窗口源 P95 6.29ms、最坏 26ms；快照重建偶发更慢时 80ms 兜底
    fn budget_ms(&self) -> u64 {
        80
    }
    fn search(&self, query: &str, _conn: Option<&rusqlite::Connection>) -> Vec<SearchItem> {
        search(query, 5)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::MatchForms;
    use std::cell::Cell;
    use std::sync::Mutex;
    use std::sync::mpsc;

    struct FakeClock {
        now: Cell<Instant>,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                now: Cell::new(Instant::now()),
            }
        }
        fn now(&self) -> Instant {
            self.now.get()
        }
        fn advance(&self, d: Duration) {
            self.now.set(self.now.get() + d);
        }
    }

    fn test_entry(hwnd: isize, title: &str, process: &str) -> WinEntry {
        WinEntry {
            hwnd,
            title: title.into(),
            process: process.into(),
            forms: MatchForms::new(&format!("{title} {process}")),
        }
    }

    #[test]
    fn 挂起窗口跳过且正常窗口进入快照() {
        let clock = FakeClock::new();
        let started = clock.now();
        let handles = [0x11isize, 0x12, 0x13];
        let result = collect_bounded(
            &handles,
            ENUM_BUDGET,
            WINDOW_BUDGET,
            || clock.now(),
            |hwnd, timeout| match hwnd {
                0x12 => {
                    // 模拟挂起窗口：消耗完整窗口预算后按无响应返回
                    clock.advance(timeout);
                    ProbeOutcome::Unresponsive
                }
                _ => {
                    clock.advance(Duration::from_millis(1));
                    ProbeOutcome::Entry(test_entry(hwnd, &format!("窗口{hwnd}"), "app.exe"))
                }
            },
        );
        assert!(!result.budget_hit);
        assert_eq!(result.skipped, 1, "挂起窗口应计入 skipped");
        let hwnds: Vec<isize> = result.entries.iter().map(|e| e.hwnd).collect();
        assert_eq!(hwnds, vec![0x11, 0x13]);
        let elapsed = clock.now().saturating_duration_since(started);
        assert!(elapsed <= ENUM_BUDGET, "枚举应在预算内：{elapsed:?}");
    }

    #[test]
    fn 单窗口超时结果丢弃且不重试() {
        let clock = FakeClock::new();
        let handles = [1isize, 2, 3];
        let result = collect_bounded(
            &handles,
            Duration::from_millis(80),
            Duration::from_millis(20),
            || clock.now(),
            |hwnd, timeout| {
                if hwnd == 2 {
                    // 无视窗口预算、耗时超过上限后才返回：结果应被丢弃并记 skipped
                    clock.advance(timeout + Duration::from_millis(5));
                } else {
                    clock.advance(Duration::from_millis(1));
                }
                ProbeOutcome::Entry(test_entry(hwnd, &format!("窗口{hwnd}"), "app.exe"))
            },
        );
        assert_eq!(result.skipped, 1);
        let hwnds: Vec<isize> = result.entries.iter().map(|e| e.hwnd).collect();
        assert_eq!(hwnds, vec![1, 3], "超时窗口不重试、不进入快照");
        assert!(!result.budget_hit);
    }

    #[test]
    fn 枚举预算耗尽保留旧快照() {
        let clock = FakeClock::new();
        let cell = SnapshotCell::new();
        let old = Arc::new(vec![test_entry(0xA0, "旧快照窗口", "old.exe")]);
        cell.publish(Arc::clone(&old));
        let handles = [1isize, 2, 3, 4];
        let report = refresh_once(
            &cell,
            &handles,
            Duration::from_millis(80),
            Duration::from_millis(40),
            || clock.now(),
            |_hwnd, timeout| {
                clock.advance(timeout);
                ProbeOutcome::Unresponsive
            },
        );
        assert!(report.budget_hit);
        assert!(report.kept_old);
        assert_eq!(report.fresh, 0);
        assert_eq!(
            report.skipped, 2,
            "40ms 预算：前两个窗口各耗尽 40ms 后耗尽整轮"
        );
        assert_eq!(report.windows, 1);
        assert_eq!(report.total_ms, 80.0);
        let now_snap = cell.read().expect("旧快照仍可读");
        assert!(
            Arc::ptr_eq(&old, &now_snap),
            "回退旧快照应保留原 Arc，不重建"
        );
        let got = search_cell(&cell, "旧快照", 5);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "win:a0");
    }

    #[test]
    fn 首份快照预算耗尽发布partial() {
        let clock = FakeClock::new();
        let cell = SnapshotCell::new();
        let handles = [1isize, 2, 3];
        let report = refresh_once(
            &cell,
            &handles,
            Duration::from_millis(30),
            Duration::from_millis(50),
            || clock.now(),
            |hwnd, timeout| {
                if hwnd == 1 {
                    clock.advance(Duration::from_millis(5));
                    ProbeOutcome::Entry(test_entry(hwnd, "先完成的窗口", "app.exe"))
                } else {
                    clock.advance(timeout);
                    ProbeOutcome::Unresponsive
                }
            },
        );
        assert!(report.budget_hit);
        assert!(!report.kept_old);
        assert_eq!(report.fresh, 1);
        assert_eq!(report.windows, 1);
        assert_eq!(report.skipped, 1);
        let got = search_cell(&cell, "先完成", 5);
        assert_eq!(got.len(), 1, "首份快照未成就保留已完成的 partial");

        // 首份快照一个也没探到：不发布空表，下轮重试
        let clock2 = FakeClock::new();
        let empty_cell = SnapshotCell::new();
        let report2 = refresh_once(
            &empty_cell,
            &handles,
            Duration::from_millis(20),
            Duration::from_millis(30),
            || clock2.now(),
            |_hwnd, timeout| {
                clock2.advance(timeout);
                ProbeOutcome::Unresponsive
            },
        );
        assert!(report2.budget_hit);
        assert!(!report2.kept_old);
        assert_eq!(report2.fresh, 0);
        assert_eq!(report2.windows, 0);
        assert!(empty_cell.read().is_none(), "空 partial 不应发布");
    }

    #[test]
    fn 搜索读快照不等待后台枚举() {
        let cell = Arc::new(SnapshotCell::new());
        cell.publish(Arc::new(vec![test_entry(0x10, "旧快照窗口", "old.exe")]));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let cell_t = Arc::clone(&cell);
        let handles = [0x20isize, 0x21];
        let worker = std::thread::spawn(move || {
            let mut first = true;
            refresh_once(
                &cell_t,
                &handles,
                Duration::from_secs(2),
                Duration::from_secs(1),
                Instant::now,
                move |hwnd, _timeout| {
                    if first {
                        first = false;
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv();
                    }
                    ProbeOutcome::Entry(test_entry(hwnd, &format!("新窗口{hwnd}"), "new.exe"))
                },
            )
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("后台枚举应已进入探针");
        // 枚举阻塞期间：搜索只读旧快照，不 join 后台线程
        let at = Instant::now();
        let got = search_cell(&cell, "旧快照", 5);
        let elapsed = at.elapsed();
        assert!(
            elapsed < Duration::from_millis(80),
            "搜索不应等待枚举：{elapsed:?}"
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "win:10");
        let read_wait = cell.read_wait_max_us.load(Ordering::Relaxed);
        assert!(read_wait < 1_000, "读快照锁等待应极短：{read_wait}µs");
        release_tx.send(()).unwrap();
        let report = worker.join().unwrap();
        assert_eq!(report.windows, 2);
        assert_eq!(search_cell(&cell, "新窗口", 5).len(), 2);
    }

    #[test]
    fn 正常窗口匹配排序与条目字段不变() {
        let entries = vec![
            test_entry(0xA, "Visual Studio Code", "Code.exe"),
            test_entry(0xB, "code helper", "helper.exe"),
            test_entry(0xC, "记事本", "notepad.exe"),
            test_entry(0xD, "Google Chrome", "chrome.exe"),
        ];
        let cell = SnapshotCell::new();
        cell.publish(Arc::new(entries));
        let got = search_cell(&cell, "  Code ", 5);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].id, "win:b", "前缀命中应排在包含命中之前");
        assert_eq!(got[1].id, "win:a");
        assert_eq!(got[0].title, "code helper");
        assert_eq!(got[0].subtitle, "helper.exe");
        assert_eq!(got[0].kind, "win");
        assert_eq!(got[0].target, "11");
        assert!(!got[0].pinned);
        assert!(got[0].icon.is_none() && got[0].icon_key.is_none());
        let first_score = MatchForms::new("code helper helper.exe")
            .score("code")
            .unwrap();
        let second_score = MatchForms::new("Visual Studio Code code.exe")
            .score("code")
            .unwrap();
        assert!((got[0].score - first_score * 0.55).abs() < 1e-4);
        assert!((got[1].score - (second_score * 0.55 - 1.0)).abs() < 1e-4);
        let pinyin = search_cell(&cell, "jishiben", 5);
        assert_eq!(pinyin[0].id, "win:c");
        let one = search_cell(&cell, "code", 1);
        assert_eq!(one.len(), 1, "limit 截断不变");
        assert!(search_cell(&SnapshotCell::new(), "code", 5).is_empty());
    }

    #[test]
    fn 快照线程周期刷新且可停止() {
        let (tx, rx) = mpsc::channel::<()>();
        let hits = Arc::new(AtomicU64::new(0));
        let hits_t = Arc::clone(&hits);
        let handle = std::thread::spawn(move || {
            snapshot_loop(&rx, Duration::from_millis(10), move || {
                hits_t.fetch_add(1, Ordering::Relaxed);
            });
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while hits.load(Ordering::Relaxed) < 3 {
            assert!(Instant::now() < deadline, "周期刷新应连续运行至少 3 轮");
            std::thread::sleep(Duration::from_millis(5));
        }
        tx.send(()).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn 慢刷新也休眠不退化成忙循环() {
        let (tx, rx) = mpsc::channel::<()>();
        let starts = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let starts_t = Arc::clone(&starts);
        let handle = std::thread::spawn(move || {
            snapshot_loop(&rx, Duration::from_millis(80), move || {
                starts_t.lock().unwrap().push(Instant::now());
                std::thread::sleep(Duration::from_millis(100));
            });
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if starts.lock().unwrap().len() >= 2 {
                break;
            }
            assert!(Instant::now() < deadline, "慢刷新应至少完成两轮");
            std::thread::sleep(Duration::from_millis(10));
        }
        tx.send(()).unwrap();
        handle.join().unwrap();
        let starts = starts.lock().unwrap();
        // 刷新 100ms 已超过 80ms 周期：旧实现等待时间算成 0 会立即 continue
        // （起点间隔 ≈100ms），修复后每轮结束仍休眠等待，起点间隔 ≈180ms
        let gap = starts[1].duration_since(starts[0]);
        assert!(
            gap >= Duration::from_millis(160),
            "慢刷新后必须休眠退避，实际起点间隔 {gap:?}"
        );
    }
}
