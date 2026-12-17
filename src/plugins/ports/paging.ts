/// 端口工作台的分页与虚拟列表口径（纯函数，便于单测锁定语义）。
///
/// #26-B：两层收口，缺一不可——
/// - **后端分页**：只取当前页的行。旧协议一次返回全部连接，
///   onlyListen=false 时本机轻松几千行，IPC 载荷与渲染都失控
/// - **前端虚拟列表**：页内只渲染视口可见的行。页大小调大（用户手动翻页
///   之外的场景）也不会因为一次渲染几百行而掉帧
///
/// 行高常量必须与 ports.css 的 `.zap-ports-table td` 高度一致——
/// 首帧后按真实行高实测校正一次（字体/缩放会让硬编码漂）。

/// 行高（像素）：与 ports.css 的行高一致
export const PORT_ROW_H = 27;
/// 视口外多渲染的行数：滚动时提前备货，避免快速滚动露白
export const PORT_OVERSCAN = 6;

/// 总页数：至少 1（空列表也要有稳定的「第 1/1 页」口径）
export function pageCountOf(total: number, pageSize: number): number {
  if (pageSize <= 0) return 1;
  return Math.max(1, Math.ceil(Math.max(0, total) / pageSize));
}

/// 页号 → 后端请求参数（limit/offset）
export function pageRequest(
  page: number,
  pageSize: number,
): { limit: number; offset: number } {
  const safe = Math.max(0, Math.floor(page));
  return { limit: pageSize, offset: safe * pageSize };
}

/// 虚拟窗口：按滚动位置算可见行区间 + 上下占位高度（像素）。
/// 占位高度让滚动条长度与真实行数一致（否则滚动条按可见行数算，滚不到底）
export function visibleWindow(
  scrollTop: number,
  viewportH: number,
  rowH: number,
  count: number,
  overscan: number = PORT_OVERSCAN,
): { start: number; end: number; topPad: number; bottomPad: number } {
  if (count <= 0 || rowH <= 0) {
    return { start: 0, end: 0, topPad: 0, bottomPad: 0 };
  }
  const top = Math.max(0, scrollTop);
  const first = Math.max(0, Math.floor(top / rowH) - overscan);
  const visible = Math.ceil(Math.max(0, viewportH) / rowH) + overscan * 2;
  const end = Math.min(count, first + visible);
  return {
    start: first,
    end,
    topPad: first * rowH,
    bottomPad: (count - end) * rowH,
  };
}
