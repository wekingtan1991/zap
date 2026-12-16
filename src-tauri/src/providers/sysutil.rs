//! Win32 进程/窗口小工具，供剪贴板来源检测与窗口切换器共用

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

/// PID→进程名缓存 TTL（#24）：PID 会被系统复用，过期后重新解析；5 秒覆盖
/// 若干轮窗口快照，又能在复用后快速纠偏
pub(crate) const PID_STEM_TTL: Duration = Duration::from_secs(5);
const PID_STEM_CACHE_CAP: usize = 4096;

struct StemEntry {
    stem: String,
    expires_at: Instant,
}

/// pid → 进程名缓存：OpenProcess + QueryFullProcessImageName 不便宜；
/// TTL 到期重新解析防 pid 复用串名，超上限整体清空防无限增长
static PID_STEMS: LazyLock<Mutex<HashMap<u32, StemEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn cache_get(cache: &HashMap<u32, StemEntry>, pid: u32, now: Instant) -> Option<String> {
    cache
        .get(&pid)
        .filter(|e| now < e.expires_at)
        .map(|e| e.stem.clone())
}

fn cache_put(
    cache: &mut HashMap<u32, StemEntry>,
    pid: u32,
    stem: String,
    now: Instant,
    ttl: Duration,
) {
    if cache.len() >= PID_STEM_CACHE_CAP {
        cache.clear();
    }
    cache.insert(
        pid,
        StemEntry {
            stem,
            expires_at: now + ttl,
        },
    );
}

pub fn hwnd_pid(hwnd: HWND) -> Option<u32> {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    (pid != 0).then_some(pid)
}

pub fn process_path_of_pid(pid: u32) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        // 句柄必须归还（2026-11-04 P1）：watcher 每条剪贴板文本事件都查来源，
        // 不关闭 = 常驻进程内核句柄无界累积
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

pub fn process_stem_of_pid(pid: u32) -> Option<String> {
    let now = Instant::now();
    {
        let cache = PID_STEMS.lock().expect("pid stems poisoned");
        if let Some(stem) = cache_get(&cache, pid, now) {
            return Some(stem);
        }
    }
    // 慢路径不持缓存锁：OpenProcess 可能阻塞其他命中缓存的调用方
    let stem = process_path_of_pid(pid).and_then(|path| {
        Path::new(&path)
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
    })?;
    let mut cache = PID_STEMS.lock().expect("pid stems poisoned");
    cache_put(&mut cache, pid, stem.clone(), Instant::now(), PID_STEM_TTL);
    Some(stem)
}

/// 以管理员身份运行（ShellExecuteW "runas"，弹一次 UAC；取消/失败返回 Err）
pub fn run_as_admin(path: &str) -> Result<(), String> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::PCWSTR;

    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file = super::util::wide(path);
    let h = unsafe {
        ShellExecuteW(
            Some(HWND::default()),
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    // 返回值 > 32 为成功（<=32 是 SE_ERR 错误码）
    if h.0 as isize > 32 {
        Ok(())
    } else {
        Err(format!(
            "管理员启动失败（ShellExecute 代码 {}）",
            h.0 as isize
        ))
    }
}

/// 资源管理器中定位并选中文件（explorer /select）。路径不存在时报错而非静默打开别处
pub fn reveal_in_explorer(path: &str) -> Result<(), String> {
    if !Path::new(path).exists() {
        return Err("文件已不存在或被移动".into());
    }
    // raw_arg 把整串原样下发 CreateProcess：路径里出现 " 会提前闭合引号，
    // 后续字符被 explorer 当作新参数解析。Windows 文件名本就禁止 "，
    // 显式拒绝即可堵住被篡改的 IPC 参数，同时保持 /select 同参的真机行为不变。
    if path.contains('"') || path.chars().any(|c| c.is_control()) {
        return Err("路径含有非法字符".into());
    }
    let mut cmd = std::process::Command::new("explorer");
    #[cfg(windows)]
    {
        // /select 与带空格路径必须同参（explorer 的古怪解析），raw_arg 控制引号原样下发
        use std::os::windows::process::CommandExt;
        cmd.raw_arg(format!("/select,\"{}\"", path));
    }
    cmd.spawn().map_err(|e| e.to_string())?;
    Ok(())
}

/// 向窗口投递 WM_CLOSE：走窗口自身的关闭流程（未保存的文档会弹确认），不是强杀进程。
/// 窗口此时可能已被用户关掉——投递失败报错，成功（含静默吞掉的窗口）即返回
#[cfg(windows)]
pub fn close_window(hwnd_val: isize) -> Result<(), String> {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    let hwnd = HWND(hwnd_val as *mut core::ffi::c_void);
    unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)).map_err(|e| e.to_string()) }
}

#[cfg(not(windows))]
pub fn close_window(_hwnd_val: isize) -> Result<(), String> {
    Err("仅支持 Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid缓存命中与ttl过期重查() {
        let mut cache: HashMap<u32, StemEntry> = HashMap::new();
        let t0 = Instant::now();
        assert_eq!(cache_get(&cache, 7, t0), None);
        cache_put(&mut cache, 7, "old.exe".into(), t0, PID_STEM_TTL);
        assert_eq!(
            cache_get(&cache, 7, t0 + Duration::from_secs(1)).as_deref(),
            Some("old.exe")
        );
        // TTL 到期后不再返回旧名：生产路径会重新解析进程路径
        assert_eq!(cache_get(&cache, 7, t0 + PID_STEM_TTL), None);
        // 模拟 PID 复用：重新解析拿到新名并覆盖
        cache_put(
            &mut cache,
            7,
            "new.exe".into(),
            t0 + PID_STEM_TTL,
            PID_STEM_TTL,
        );
        assert_eq!(
            cache_get(&cache, 7, t0 + PID_STEM_TTL + Duration::from_secs(1)).as_deref(),
            Some("new.exe")
        );
    }

    #[test]
    fn pid缓存超上限清空防无限增长() {
        let mut cache: HashMap<u32, StemEntry> = HashMap::new();
        let now = Instant::now();
        for pid in 0..PID_STEM_CACHE_CAP as u32 {
            cache_put(&mut cache, pid, format!("p{pid}.exe"), now, PID_STEM_TTL);
        }
        assert_eq!(cache.len(), PID_STEM_CACHE_CAP);
        cache_put(&mut cache, 999_999, "last.exe".into(), now, PID_STEM_TTL);
        assert_eq!(cache.len(), 1, "超上限整体清空再插入");
        assert_eq!(cache_get(&cache, 999_999, now).as_deref(), Some("last.exe"));
    }
}
