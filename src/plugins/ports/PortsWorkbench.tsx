import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ArrowLeft, ChevronLeft, ChevronRight, Network, RefreshCw, TriangleAlert } from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { useDialogA11y } from "@/hooks/useDialogA11y";
import { useEscCapture } from "@/hooks/useEscCapture";
import { PanelHeader, type PanelProps } from "@/plugins/panel";
import { PORT_OVERSCAN, PORT_ROW_H, pageCountOf, pageRequest, visibleWindow } from "./paging";
import type { PortEntry, PortPage } from "./types";

interface Props extends PanelProps {
  /// 从搜索条目带来的初始端口；null = 全量列表
  initialPort: number | null;
}

/// 单页行数：与后端 DEFAULT_PAGE_ROWS 一致（后端回包后会以它的 limit 为准）
const DEFAULT_PAGE_SIZE = 200;

/// 端口工作台：取表与结束进程都在后端（IP Helper），前端只管展示与确认。
/// 刻意不挂 usePanelPaste —— 本面板有 input，而那个 hook 的前提是「面板无
/// 可编辑元素」（panel.tsx:51-52 明写），挂上会吞掉输入框里的粘贴。
///
/// #26-B：onlyListen=false 时本机几千行，旧实现一次取回并渲染 → 秒级卡顿。
/// 现在后端按页取、前端按视口只渲染可见行（分页 + 虚拟列表两层收口）。
export function PortsWorkbench({ initialPort, onBack, focusRef }: Props) {
  const [text, setText] = useState(
    initialPort === null ? "" : String(initialPort),
  );
  const [debounced, setDebounced] = useState(text);
  const [onlyListen, setOnlyListen] = useState(true);
  const [rows, setRows] = useState<PortEntry[]>([]);
  /** 过滤后的总行数（分页器据此算页数） */
  const [total, setTotal] = useState(0);
  const [page, setPage] = useState(0);
  /**
   * 页大小：首次用前端默认，后端回包后以 res.limit 为准
   * （页大小是后端口径，前端不自己另定一套）
   */
  const [pageSize, setPageSize] = useState(DEFAULT_PAGE_SIZE);
  const [loading, setLoading] = useState(false);
  const [err, setErr] = useState("");
  const [confirm, setConfirm] = useState<PortEntry | null>(null);
  const dialogRef = useRef<HTMLDivElement | null>(null);
  const bodyRef = useRef<HTMLDivElement | null>(null);
  const reqSeq = useRef(0);
  // 虚拟列表状态：滚动位置与视口高度（滚动位置要进 state 才能算窗口）
  const [scrollTop, setScrollTop] = useState(0);
  const [viewportH, setViewportH] = useState(0);
  const [rowH, setRowH] = useState(PORT_ROW_H);

  useDialogA11y(dialogRef, confirm !== null);
  // Esc 互斥：弹窗存活时只取消弹窗，否则退回主面板（VaultDetailView.tsx:133-136）
  useEscCapture(() => setConfirm(null), confirm !== null);
  useEscCapture(onBack, confirm === null);

  // 过滤词防抖：端口走后端 filter，进程名/PID 走后端 query（都在服务端过滤，
  // 前端不再拿到全量再筛——那正是几千行卡顿的来源）
  useEffect(() => {
    const timer = setTimeout(() => setDebounced(text), 150);
    return () => clearTimeout(timer);
  }, [text]);

  const filterPort = useMemo(() => {
    const t = debounced.trim();
    if (!/^\d{1,5}$/.test(t)) return null;
    const n = Number(t);
    return n > 0 && n <= 65535 ? n : null;
  }, [debounced]);

  const load = useCallback(async () => {
    const seq = ++reqSeq.current;
    setLoading(true);
    try {
      const t = debounced.trim();
      const req = pageRequest(page, pageSize);
      const res = await invoke<PortPage>("ports_list", {
        filter: filterPort,
        onlyListen,
        query: filterPort === null && t ? t : null,
        limit: req.limit,
        offset: req.offset,
      });
      if (seq !== reqSeq.current) return;
      setRows(res.rows);
      setTotal(res.total);
      // 页大小以后端口径为准（前端默认只是首次请求的猜测值）
      if (res.limit && res.limit !== pageSize) setPageSize(res.limit);
      setErr("");
      // 后端把越界偏移收敛到末页（翻页竞态/过滤后行数变少）：跟回真实页号，
      // 否则页码与内容对不上
      if (res.offset !== req.offset) {
        setPage(Math.floor(res.offset / (res.limit || pageSize)));
      }
    } catch (e) {
      if (seq !== reqSeq.current) return;
      setErr(String(e));
      setRows([]);
      setTotal(0);
    } finally {
      if (seq === reqSeq.current) setLoading(false);
    }
  }, [debounced, filterPort, onlyListen, page, pageSize]);

  useEffect(() => {
    void load();
  }, [load]);

  // 过滤条件变了回到第一页：过滤后的结果集与旧页号无对应关系
  const changeFilter = useCallback((v: string) => {
    setText(v);
    setPage(0);
  }, []);
  const changeOnlyListen = useCallback((v: boolean) => {
    setOnlyListen(v);
    setPage(0);
  }, []);

  // 滚动：位置进 state（虚拟窗口要按它算可见行），吸附态类名直接挂 DOM
  // （不进 state——否则每次滚动都拖着整张表重渲）
  useEffect(() => {
    const el = bodyRef.current;
    if (!el) return;
    const sync = () => {
      el.classList.toggle("is-scrolled", el.scrollTop > 0);
      setScrollTop(el.scrollTop);
    };
    sync();
    el.addEventListener("scroll", sync, { passive: true });
    setViewportH(el.clientHeight);
    const ro = new ResizeObserver(() => setViewportH(el.clientHeight));
    ro.observe(el);
    return () => {
      el.removeEventListener("scroll", sync);
      ro.disconnect();
    };
  }, []);

  // 行数变化时重新同步一次吸附类名：空态切回表格后不该残留旧的 is-scrolled
  useEffect(() => {
    const el = bodyRef.current;
    if (el) el.classList.toggle("is-scrolled", el.scrollTop > 0);
  }, [rows.length]);

  // 翻页后回到顶部：否则滚动位置停在上一页的偏移，新页只渲染尾部行、
  // 顶部留一大片空白（页内容与滚动位置对不上）
  useEffect(() => {
    const el = bodyRef.current;
    if (el) el.scrollTop = 0;
    setScrollTop(0);
  }, [page]);

  // 行高实测校正：字体与缩放会让硬编码的行高漂，首帧后按真实行高改一次
  useLayoutEffect(() => {
    const tr = bodyRef.current?.querySelector<HTMLTableRowElement>(
      "tbody tr[data-row]",
    );
    const h = tr?.getBoundingClientRect().height;
    if (h && h > 0) {
      setRowH((prev) => (Math.abs(prev - h) > 0.5 ? h : prev));
    }
  }, [rows]);

  // 可见行窗口：只渲染视口内的行，上下文外多渲染几行防露白
  const win = useMemo(
    () => visibleWindow(scrollTop, viewportH, rowH, rows.length, PORT_OVERSCAN),
    [scrollTop, viewportH, rowH, rows.length],
  );
  const visible = useMemo(() => rows.slice(win.start, win.end), [rows, win]);

  const pageCount = pageCountOf(total, pageSize);

  const doKill = useCallback(
    async (row: PortEntry) => {
      setConfirm(null);
      try {
        const msg = await invoke<string>("ports_kill", {
          port: row.port,
          pid: row.pid,
          startedAt: row.startedAt,
        });
        toast.success(msg);
      } catch (e) {
        toast.error(String(e));
      }
      await load();
    },
    [load],
  );

  const permissionDenied = /拒绝访问|access denied|Win32 5\b/i.test(err);

  return (
    <div className="zap-panel zap-ports-panel outline-none" tabIndex={-1} ref={focusRef}>
      <PanelHeader icon={<Network className="size-4" />} tag="端口查询">
        {!err && (
          <span className="zap-ports-count">
            {loading ? "查询中…" : `共 ${total} 条`}
          </span>
        )}
        <input
          className="zap-ports-filter"
          value={text}
          onChange={(e) => changeFilter(e.target.value)}
          placeholder="端口 / 进程名 / PID"
          aria-label="过滤端口或进程"
        />
        <label className="zap-ports-toggle">
          <input
            type="checkbox"
            checked={onlyListen}
            onChange={(e) => changeOnlyListen(e.target.checked)}
          />
          只看监听
        </label>
        <Button
          variant="ghost"
          size="icon-sm"
          aria-label="刷新"
          onClick={() => void load()}
        >
          <RefreshCw className="size-3.5" />
        </Button>
        <Button
          variant="ghost"
          size="sm"
          className="h-6 px-2 text-xs text-muted-foreground hover:text-foreground"
          onClick={onBack}
        >
          <ArrowLeft className="size-3" />
          返回（Esc）
        </Button>
      </PanelHeader>

      <div className="zap-ports-body" ref={bodyRef}>
        {err ? (
          <div className="zap-ports-empty">
            <TriangleAlert className="size-4" />
            <span>
              {permissionDenied
                ? "权限不足：请以管理员身份运行 zap 后重试"
                : `端口表读取失败：${err}`}
            </span>
          </div>
        ) : loading && rows.length === 0 ? (
          <div className="zap-ports-empty">正在查询端口占用…</div>
        ) : rows.length === 0 ? (
          <div className="zap-ports-empty">
            {filterPort !== null ? (
              <>
                <span>
                  端口 {filterPort} 当前未被进程占用，可以直接启动服务。
                </span>
                <span className="zap-ports-hint">
                  若仍报「Address already in use」，可能被 Windows / Hyper-V / WSL
                  保留端口段占用，可用 netsh interface ipv4 show excludedportrange
                  protocol=tcp 查看。
                </span>
              </>
            ) : (
              <span>没有匹配的端口占用记录。</span>
            )}
          </div>
        ) : (
          <table className="zap-ports-table">
            <thead>
              <tr>
                <th>端口</th>
                <th>协议</th>
                <th>状态</th>
                <th>本地地址</th>
                <th>PID</th>
                <th>进程</th>
                <th aria-label="操作" />
              </tr>
            </thead>
            <tbody>
              {/* 虚拟列表占位行：撑出未渲染区域的高度，滚动条长度与真实行数一致 */}
              {win.topPad > 0 && (
                <tr className="zap-ports-vspace" aria-hidden>
                  <td colSpan={7} style={{ height: win.topPad }} />
                </tr>
              )}
              {visible.map((r) => (
                <tr
                  key={`${r.port}:${r.pid}`}
                  data-row
                  className={
                    initialPort === r.port ? "zap-ports-hit" : undefined
                  }
                >
                  <td className="zap-ports-port">{r.port}</td>
                  <td>{r.family}</td>
                  <td>{r.state}</td>
                  <td className="zap-ports-mono" title={r.localAddr}>
                    {r.localAddr}
                  </td>
                  <td>{r.pid}</td>
                  <td
                    className="zap-ports-proc"
                    title={r.processPath ?? r.processName}
                  >
                    {r.processName}
                  </td>
                  <td>
                    <Button
                      variant="ghost"
                      size="sm"
                      className="zap-ports-kill"
                      disabled={r.protected}
                      title={
                        r.protected
                          ? "系统/受保护进程，不能结束"
                          : `结束 ${r.processName}（PID ${r.pid}）`
                      }
                      onClick={() => setConfirm(r)}
                    >
                      结束
                    </Button>
                  </td>
                </tr>
              ))}
              {win.bottomPad > 0 && (
                <tr className="zap-ports-vspace" aria-hidden>
                  <td colSpan={7} style={{ height: win.bottomPad }} />
                </tr>
              )}
            </tbody>
          </table>
        )}
      </div>

      {/* 分页条：只在多页时出现（单页不占面板高度） */}
      {pageCount > 1 && (
        <div className="zap-ports-pager">
          <Button
            variant="ghost"
            size="sm"
            disabled={page <= 0 || loading}
            onClick={() => setPage((p) => Math.max(0, p - 1))}
            aria-label="上一页"
          >
            <ChevronLeft className="size-3.5" />
            上一页
          </Button>
          <span className="zap-ports-pageinfo">
            第 {page + 1}/{pageCount} 页 · 共 {total} 条
          </span>
          <Button
            variant="ghost"
            size="sm"
            disabled={page + 1 >= pageCount || loading}
            onClick={() => setPage((p) => p + 1)}
            aria-label="下一页"
          >
            下一页
            <ChevronRight className="size-3.5" />
          </Button>
        </div>
      )}

      {confirm && (
        <div
          className="zap-dialog-backdrop"
          onClick={() => setConfirm(null)}
        >
          <div
            ref={dialogRef}
            className="zap-dialog zap-ports-dialog"
            role="alertdialog"
            aria-modal="true"
            aria-label="结束进程确认"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="zap-confirm-text">
              <TriangleAlert className="size-3.5" />
              强制结束可能丢失未保存数据，确认结束端口&nbsp;{confirm.port} 的进程？
            </div>
            <div className="zap-ports-dialog-info">
              <div>
                <span>PID</span>
                <b>{confirm.pid}</b>
              </div>
              <div>
                <span>进程</span>
                <b>{confirm.processName}</b>
              </div>
              <div>
                <span>路径</span>
                <b title={confirm.processPath ?? ""}>
                  {confirm.processPath ?? "（未知）"}
                </b>
              </div>
              <div>
                <span>启动时间</span>
                <b>
                  {confirm.startedAt
                    ? new Date(confirm.startedAt).toLocaleString()
                    : "（未知）"}
                </b>
              </div>
            </div>
            <div className="zap-confirm-actions">
              {/* 安全动作降为 outline：危险动作才是唯一着色按钮（设置页退出
                  确认同款层级），焦点仍默认停在取消上 */}
              <Button autoFocus variant="outline" onClick={() => setConfirm(null)}>
                取消
              </Button>
              <Button
                variant="destructive"
                onClick={() => void doKill(confirm)}
              >
                确认结束
              </Button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
