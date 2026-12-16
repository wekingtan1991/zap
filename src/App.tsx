import React, {
  useMemo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { toast } from "sonner";
import { Lock, Zap } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Toaster } from "@/components/ui/sonner";
import { TooltipProvider } from "@/components/ui/tooltip";
import { kindUi, type ItemActions } from "@/plugins/registry";
import { routeItem } from "@/plugins/dispatch";
import { clipRowId, type DockEntry, type SearchItem } from "@/plugins/types";
import {
  kickEverythingEnsure,
  runCommand,
  startupEntries,
  toolEntries,
  type CommandCtx,
} from "@/plugins/commands";
import { EMPTY_FORM, type AccountForm } from "@/plugins/vault/VaultFormView";
import { useVaultActions } from "@/plugins/vault/useVaultActions";
import { initialPortOf } from "@/plugins/ports/types";
import { PanelFooter } from "@/views/PanelFooter";
import { ResultsContextMenu } from "@/views/ResultsContextMenu";
import { ResultsList } from "@/views/ResultsList";
import { ToolDock } from "@/views/ToolDock";
import { useMergeMode } from "@/views/useMergeMode";
import { useUpdater } from "@/views/useUpdater";
import { applyAppearance, applyPanelTransparency, type Appearance } from "@/lib/appearance";
import { startDragOut } from "@/lib/dragOut";
import { cachedIcon, ensureIcons } from "@/lib/iconCache";
import { ErrorBoundary } from "@/views/ErrorBoundary";
import {
  VAULT_ADD_ENTRY,
  VAULT_IMPORT_ENTRY,
  type View,
  type WorkbenchSource,
} from "@/views/appTypes";
import { renderSubViews } from "@/views/SubViews";
import { formatSearchPerf, type SearchTiming } from "@/lib/perf";
import {
  mergeSearchPartial,
  type SearchPartialPayload,
} from "@/lib/searchStream";

function AppView() {
  const [query, setQuery] = useState("");
  const [items, setItems] = useState<SearchItem[]>([]);
  /// 搜索链路采样（#21）：命令处记 invoke 往返，items 落地后的 layout effect
  /// 记 DOM commit——分开才能区分「后端慢」与「渲染慢」
  const pendingPerfRef = useRef<SearchTiming | null>(null);
  /// 常驻工具 Dock：后端插件入口 + 前端状态注入（Everything），与结果列表
  /// 完全分离——入口不再占列表黄金地产，Dock 空态/搜索态位置恒定
  const [dockEntries, setDockEntries] = useState<DockEntry[]>([]);
  const [dockExtra, setDockExtra] = useState<DockEntry[]>([]);
  const dock = useMemo(
    () => [...dockEntries, ...dockExtra],
    [dockEntries, dockExtra]
  );
  /// 图标按需拉取（apps 段）：条目只带 iconKey，命中缓存前渲染退回角标。
  /// items 变化时收集缺失键批量请求（ensureIcons 内部对已缓存与在途去重），
  /// 到货 bump iconTick 让 iconFor 引用翻新——ResultRow memo 随之重渲一次
  const [iconTick, setIconTick] = useState(0);
  const iconFor = useCallback(
    (it: SearchItem) =>
      it.icon ?? (it.iconKey ? cachedIcon(it.iconKey) : undefined),
    // iconTick 仅作失效键：缓存到货后引用翻新，行 memo 以引用变化重渲
    [iconTick]
  );
  useEffect(() => {
    const keys: string[] = [];
    for (const it of items) {
      if (!it.icon && it.iconKey) keys.push(it.iconKey);
    }
    if (keys.length > 0) ensureIcons(keys, () => setIconTick((t) => t + 1));
  }, [items]);
  const [active, setActive] = useState(0);
  const [busy, setBusy] = useState(false);
  const [panelVisible, setPanelVisible] = useState(false);
  const [shownTick, setShownTick] = useState(0);
  const [view, setView] = useState<View>({ kind: "main" });
  const inputRef = useRef<HTMLInputElement>(null);
  const queryRef = useRef("");
  const busyRef = useRef(false);
  /// 长耗时 cmd（Everything 安装/启动）的等待代次：面板隐藏即 +1，
  /// 让在途回执作废，不再回写下次呼出的列表
  const setupAbortRef = useRef(0);
  /// runItem 同条目去重锚点（双击行 = 两次 click，见 runItem 注释）
  const lastRunRef = useRef({ t: 0, key: "" });
  const vaultTermRef = useRef("");
  /// 视图状态机的上一帧 kind（外观重拉只在「从设置页退出」时触发）
  const prevKindRef = useRef(view.kind);
  /// view.kind 镜像（Ctrl+, 稳定监听经 ref 读，见该 effect 注释）
  const viewKindRef = useRef(view.kind);
  const activeItemRef = useRef<HTMLDivElement | null>(null);
  const kbNavRef = useRef(false);
  /// 主面板根节点：zap://shown 时重播呼出动画（见 shown 监听内注释）
  const panelRef = useRef<HTMLDivElement>(null);
  /// 结果滚动容器：query 变化时回滚顶部（见滚动重置 effect 注释）
  const resultsRef = useRef<HTMLDivElement>(null);
  /// 应用索引就绪态（#23）：warming 时空结果提示「索引中」；转 ready bump
  /// indexReadyTick 触发搜索 effect 重搜（启动首帧搜索可能早于首扫完成）
  const [indexWarming, setIndexWarming] = useState(true);
  const [indexReadyTick, setIndexReadyTick] = useState(0);
  const indexWarmingRef = useRef(true);
  const refreshIndexState = useCallback(() => {
    void invoke<{ state: string; entries: number }>("app_index_state")
      .then((st) => {
        if (st.state !== "ready" || !indexWarmingRef.current) return;
        indexWarmingRef.current = false;
        setIndexWarming(false);
        setIndexReadyTick((t) => t + 1);
      })
      .catch(() => {
        // 旧后端/命令不可用：乐观关闭 warming，空态不得永久停在「索引中」
        if (!indexWarmingRef.current) return;
        indexWarmingRef.current = false;
        setIndexWarming(false);
        setIndexReadyTick((t) => t + 1);
      });
  }, []);
  /// #22 流式搜索：items/active 的同步镜像供慢批事件回调读取最新视图；
  /// searchSeqRef 单调分配 requestId；activeReqRef=0 表示无有效主搜索
  /// （隐藏/账号库/已失效），旧回执与旧慢批一律丢弃
  const itemsRef = useRef<SearchItem[]>([]);
  const activeRef = useRef(0);
  const searchSeqRef = useRef(0);
  const activeReqRef = useRef(0);
  const activeQueryRef = useRef("");
  const appliedReqRef = useRef(0);
  const partialBufferRef = useRef<SearchPartialPayload[]>([]);
  const visibilitySeqRef = useRef(0);
  /// 条目右键菜单（次级操作）：光标位置 + 目标条目
  const [ctxMenu, setCtxMenu] = useState<{
    x: number;
    y: number;
    item: SearchItem;
  } | null>(null);

  // 子页面（设置/详情/表单/导入/查看密码）挂载时接管焦点：主面板卸载后焦点会掉到
  // body（React 根节点之外），面板上的 onKeyDown 收不到任何按键，Esc 将失效。
  // 焦点已在面板内（如浮层输入框的 autoFocus）则不抢。
  const focusPanelRef = useCallback((el: HTMLDivElement | null) => {
    if (el && !el.contains(document.activeElement)) el.focus();
  }, []);

  const invalidateMainSearch = useCallback(() => {
    searchSeqRef.current += 1;
    activeReqRef.current = 0;
    activeQueryRef.current = "";
    appliedReqRef.current = 0;
    partialBufferRef.current = [];
  }, []);

  const commitSearchView = useCallback((list: SearchItem[], nextActive = 0) => {
    itemsRef.current = list;
    activeRef.current = nextActive;
    setItems(list);
    setActive(nextActive);
  }, []);

  const applyPartialSnapshot = useCallback((snapshot: SearchItem[]) => {
    const next = mergeSearchPartial(
      { items: itemsRef.current, active: activeRef.current },
      snapshot
    );
    if (next.items === itemsRef.current && next.active === activeRef.current) {
      return;
    }
    itemsRef.current = next.items;
    activeRef.current = next.active;
    setItems(next.items);
    setActive(next.active);
  }, []);

  // 主搜索发起的统一入口（#22）：带 requestId，快批落地后再按序合并已缓冲慢批。
  // 旧回执或查询已变时丢弃，慢批事件由监听按 activeReqRef 过滤
  const startSearchRequest = useCallback(
    (
      q: string,
      opts: { recordPerf?: boolean; guardQuery?: boolean } = {}
    ) => {
      const reqId = ++searchSeqRef.current;
      activeReqRef.current = reqId;
      activeQueryRef.current = q;
      appliedReqRef.current = 0;
      partialBufferRef.current = [];
      const t0 = performance.now();
      void invoke<SearchItem[]>("search", { query: q, requestId: reqId })
        .then((res) => {
          const t1 = performance.now();
          if (activeReqRef.current !== reqId) return;
          if (opts.guardQuery && q !== queryRef.current.trim()) {
            invalidateMainSearch();
            return;
          }
          if (opts.recordPerf !== false) {
            pendingPerfRef.current = {
              qlen: Array.from(q).length,
              t0,
              t1,
              t2: 0,
            };
          }
          appliedReqRef.current = reqId;
          commitSearchView(res, 0);
          // 事件与回执走不同通道：快批落地前到达的同请求慢批按到达序补合并
          const buffered = partialBufferRef.current;
          partialBufferRef.current = [];
          for (const part of buffered) {
            if (part.requestId === reqId) applyPartialSnapshot(part.items);
          }
        })
        .catch(() => {
          // 后端异常时保持当前列表不变
        });
    },
    [applyPartialSnapshot, commitSearchView, invalidateMainSearch]
  );

  // 可见性门控（#22）：挂载读窗口真实可见性（兼容 e2e Page.reload 后窗口
  // 已显示但不再发 zap://shown）；shown/hidden 推进代次使在途初始化失效
  useEffect(() => {
    const seq = ++visibilitySeqRef.current;
    let alive = true;
    getCurrentWindow()
      .isVisible()
      .then((v) => {
        if (alive && seq === visibilitySeqRef.current) setPanelVisible(v);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, []);

  // 异步回调（快批/慢批）写入前同步镜像，避免连续事件间读到旧 state
  useLayoutEffect(() => {
    itemsRef.current = items;
  }, [items]);
  useLayoutEffect(() => {
    activeRef.current = active;
  }, [active]);

  // layout effect 同步 queryRef：输入提交后旧请求回执可立即按当前词丢弃
  useLayoutEffect(() => {
    queryRef.current = query;
  }, [query]);

  // .zap-results 是滚动容器但不自动跟随：方向键把选中行移出可视区时滚动补位；
  // nearest 保证已在视口内时不抖动。只在键盘导航时补位——悬停也会改 active，
  // 若跟随滚动会让内容在光标下漂移。
  useEffect(() => {
    if (!kbNavRef.current) return;
    kbNavRef.current = false;
    activeItemRef.current?.scrollIntoView({ block: "nearest" });
  }, [active]);

  // 搜索词变化即回滚列表顶部：active 已复位到 0，滚动不跟随会让键盘导航
  // 从视口外起跳。置顶等动作后的列表刷新不走这里（query 未变），视线留在原地
  useEffect(() => {
    resultsRef.current?.scrollTo({ top: 0 });
  }, [query]);
  useEffect(() => {
    busyRef.current = busy;
  }, [busy]);

  // 保护域：「pw」单独输入 = 空词浏览，「pw 」后接搜索词；「pwsh」这类 pw 开头的
  // 常规搜索目标不再被劫持（旧口径 startsWith("pw") 会吃掉整个 pw* 命名空间）
  const trimmedQuery = query.trim();
  const lowered = trimmedQuery.toLowerCase();
  const isVault = lowered === "pw" || lowered.startsWith("pw ");
  const vaultTerm = isVault ? trimmedQuery.slice(2).trim() : "";

  // 工具 Dock 入口：挂载 / 每次呼出 / 从设置页退出（插件开关可能已改）各拉一次。
  // 后端 tool_entries 只读原子开关，失败保留上一帧，不让常驻细条闪烁
  const refreshDock = useCallback(() => {
    void toolEntries().then(setDockEntries);
  }, []);
  useEffect(() => {
    refreshDock();
  }, [refreshDock]);

  // 外观与透明面板随设置刷新（设置页改主题即时预览）：挂载与设置页关闭后重拉。
  // 插件开关的门控已收敛到后端（probe/入口条目按 plugin_off 跳过），前端不再缓存
  const refreshAppearance = useCallback(() => {
    invoke<{ appearance: string; panelTransparency: boolean }>("get_app_settings")
      .then((s) => {
        const mode = (["dark", "light", "system"] as const).includes(
          s.appearance as Appearance
        )
          ? (s.appearance as Appearance)
          : "dark";
        applyAppearance(mode);
        applyPanelTransparency(s.panelTransparency ?? true);
        // 窗口特效也随存档值回滚（2026-11-04 评审 R19）：透明预览不落库后，
        // 放弃更改 = 特效按存档值复位（transparency_set 现为纯预览命令）
        void invoke("transparency_set", {
          enable: s.panelTransparency ?? true,
        }).catch(() => {});
      })
      .catch(() => {});
  }, []);
  useEffect(() => {
    refreshAppearance();
  }, [refreshAppearance]);
  useEffect(() => {
    // 只在「从设置页退出」时重拉外观（评审 F8/P1-03 顺路）：其余视图切换
    // 与外观无关，进出工作台/中转站都拉一次 get_app_settings 是无谓 IPC
    if (prevKindRef.current === "settings" && view.kind !== "settings") {
      refreshAppearance();
      refreshDock(); // 设置页可开关插件，Dock 入口随之增减
    }
    prevKindRef.current = view.kind;
  }, [view.kind, refreshAppearance, refreshDock]);
  useEffect(() => {
    vaultTermRef.current = vaultTerm;
  }, [vaultTerm]);

  // 账号库搜索（cancelled 守卫：在途响应无法取消，快速输入时旧词的慢响应
  // 不得覆盖新词结果——后端各请求独立并发执行，完成顺序无保证）
  useEffect(() => {
    if (!isVault) return;
    let cancelled = false;
    const timer = setTimeout(async () => {
      try {
        const res = await invoke<SearchItem[]>("vault_search", { query: vaultTerm });
        if (cancelled) return;
        const list = [...res];
        if (!vaultTerm) list.push(VAULT_ADD_ENTRY, VAULT_IMPORT_ENTRY);
        commitSearchView(list, 0);
      } catch {
        // 忽略
      }
    }, 60);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [isVault, vaultTerm, commitSearchView]);

  // 慢源补发（#22）：仅接受当前请求；快批未落地先缓冲，已落地按快照位次合并。
  // 旧 requestId（查询已变/隐藏/旧请求后台继续）一律丢弃；事件无新条目可忽略
  useEffect(() => {
    const un = listen<SearchPartialPayload>("zap://search-partial", (e) => {
      const payload = e.payload;
      if (!payload || typeof payload.requestId !== "number") return;
      if (!Array.isArray(payload.items)) return;
      if (payload.requestId !== activeReqRef.current) return;
      // 查询提交后即便 cleanup 尚未跑（被动 effect 间隙）也丢弃旧词慢批
      if (activeQueryRef.current !== queryRef.current.trim()) {
        invalidateMainSearch();
        return;
      }
      if (appliedReqRef.current !== payload.requestId) {
        partialBufferRef.current.push(payload);
        return;
      }
      applyPartialSnapshot(payload.items);
    });
    return () => {
      un.then((f) => f());
    };
  }, [applyPartialSnapshot, invalidateMainSearch]);

  // 热键钩子启停命令归 SettingsView 持有；这里保留兜底停止（呼出重置时调用）
  const stopHkCapture = useCallback(() => {
    invoke("stop_hotkey_capture").catch(() => {});
  }, []);

  // 面板收起时清空搜索词：下次呼出天然是空状态，用户不会看到"旧内容闪一下被擦掉"。
  // 同一会话内（列表 ↔ 详情页之间）不触发此事件，搜索词自然保留。
  useEffect(() => {
    const un = listen("zap://hidden", () => {
      setQuery("");
      setActive(0);
      // #22：隐藏即失活主搜索（含已缓冲慢批）；可见性门控阻止隐藏期再发搜索
      visibilitySeqRef.current += 1;
      setPanelVisible(false);
      invalidateMainSearch();
      // 隐藏面板 = 放弃正在等待的长耗时 cmd：递代次让在途回执作废，
      // 并同步复位 busyRef（不能只靠 setBusy 的 effect，shown 可能抢在它前面）。
      // 否则 shown 里的 `if (busyRef.current) return` 会跳过重新 search，
      // 「正在准备 Everything…」占位行跨呼出残留、列表再也点不动
      setupAbortRef.current += 1;
      busyRef.current = false;
      setBusy(false);
      // 合并勾选是即时意图：跨呼出保留没有意义，隐藏即清（hook 复位）
      mergeReset();
      // 右键菜单同理：跨呼出的菜单是陈旧状态（呼出即重置视图）
      setCtxMenu(null);
    });
    return () => {
      un.then((f) => f());
    };
  }, [invalidateMainSearch]);

  // UAC 阶段结束后由后端发事件：hold 只为守住 UAC 抢焦点那几秒，拿到授权
  // （或取消）即释放，之后下载/轮询期间面板该能正常失焦即隐（2026-11-06 修复）
  useEffect(() => {
    const un = listen("zap://everything-elevated", () => {
      void invoke("set_hold_panel", { hold: false }).catch(() => {});
    });
    return () => {
      un.then((f) => f());
    };
  }, []);

  // 面板每次被呼出时重置视图状态并拉取最近剪贴板（zap://shown 由 Rust 侧在 show 后发出）
  useEffect(() => {
    const unlisten = listen("zap://shown", () => {
      // 呼出链路基线（评审 P2-01/D1）：与 zap.log 的 shown\temit 行对齐，
      // 差值即「后端 emit→前端已渲染列表」的耗时；console 不上送，纯本地
      console.info(
        `[zap] shown handled @ ${performance.now().toFixed(0)}ms`
      );
      // #22：呼出即可见并触发统一搜索 effect（空查询 0ms 延迟首帧）；
      // shownTick 兜底「可见性未变化但再次 shown」也重新拉取
      visibilitySeqRef.current += 1;
      setPanelVisible(true);
      setShownTick((t) => t + 1);
      invalidateMainSearch();
      setQuery(""); // 兜底：正常已在 zap://hidden 清空，这里不会产生可见变化
      setView({ kind: "main" });
      stopHkCapture();
      setActive(0);
      setCtxMenu(null); // 兜底：hidden 已清，这里对齐 hidden 的复位口径
      // 呼出重置为 main 后合并模式若残留会重新可用：与 hidden 同款全清
      mergeReset();
      // 重播呼出动画：面板窗口只隐藏不销毁，跨 shown 组件不重挂——
      // 移除→reflow→重挂让 panel-in 重新起播；从子视图返回走重挂的静态类
      const panel = panelRef.current;
      if (panel) {
        panel.classList.remove("zap-panel-in");
        void panel.offsetWidth; // 强制 reflow：同一帧内重置动画
        panel.classList.add("zap-panel-in");
      }
      // query 多半未变（hidden 已清空），effect 不会触发：呼出即显式回滚
      resultsRef.current?.scrollTo({ top: 0 });
      setTimeout(() => inputRef.current?.focus(), 30);
      refreshDock();
      refreshIndexState();
      if (busyRef.current) return;
      if (queryRef.current) return;
      // 首帧先出列表由搜索 effect 负责（不阻塞列表）；Everything 未装时
      // startupEntries 的端口探测最坏 3×250ms，放到其后补 Dock 入口
      void startupEntries().then((extra) => {
        if (queryRef.current) return;
        // 入口只进常驻 Dock，不再占结果行；Everything 就绪后从 Dock 摘掉
        setDockExtra(extra);
        if (extra.length === 0) return;
        kickEverythingEnsure(() => {
          if (!queryRef.current) {
            setDockExtra((cur) =>
              cur.filter((x) => x.item.id !== "cmd:everything")
            );
          }
        });
      });
    });
    return () => {
      unlisten.then((f) => f());
    };
  }, [refreshDock, invalidateMainSearch, refreshIndexState]);

  // 挂载即探测一次索引态（面板首次呼出前可能已 ready，避免闪「索引中」）；
  // 面板可见且仍 warming 时 250ms 轮询，转 ready 即停
  useEffect(() => {
    refreshIndexState();
  }, [refreshIndexState]);

  useEffect(() => {
    if (!panelVisible || !indexWarming) return;
    const timer = setInterval(refreshIndexState, 250);
    return () => clearInterval(timer);
  }, [panelVisible, indexWarming, refreshIndexState]);

  // ---------- 中转站 ----------
  // 视图期间 hold 住面板：拖拽自资源管理器的第一步就把焦点交给了 Explorer，
  // 失焦即隐会直接杀死拖放——hold 是拖拽落区的前提。释放只挂在几个出口：
  // 返回/Esc（closeStage）、进设置页（openSettings/closeSettings 统一释放）、
  // 任何隐藏路径（后端 hide_panel_window 统一释放）与重新呼出（后端兜底清零）

  const openStage = useCallback(() => {
    void invoke("set_hold_panel", { hold: true }).catch(() => {});
    setView({ kind: "stage" });
  }, []);

  const closeStage = useCallback(() => {
    void invoke("set_hold_panel", { hold: false }).catch(() => {});
    setView({ kind: "main" });
    setTimeout(() => inputRef.current?.focus(), 30);
  }, []);

  // 直达热键预设词：Rust 在 shown 之后追加发出（顺序即生效顺序），
  // 据此让面板直接落在账号库等保护域；"stage" 是视图名不是搜索词，直接切视图
  useEffect(() => {
    const un = listen<string>("zap://preset", (e) => {
      if (e.payload === "stage") {
        openStage();
        return;
      }
      setQuery(e.payload);
    });
    return () => {
      un.then((f) => f());
    };
  }, [openStage]);

  // 中转站视图开合同步后端：视图展开期间右下角落区条不出（视图内拖入即
  // 落点，角落条冗余且与面板叠放）。单一 effect 跟随 view.kind，openStage/
  // closeStage/进设置等所有进出路径自动覆盖；面板隐藏期间的清零由后端
  // hide_panel_window 兜底（前端 view 状态隐藏时不重置）
  useEffect(() => {
    invoke("set_stage_view", { active: view.kind === "stage" }).catch(() => {});
  }, [view.kind]);

  // 落区条放入失败：开面板路径的条子在呼出时已移交隐藏，条内 3s 失败文案
  // 不可见，失败原因升 toast（面板可见才有此路径——不开面板的 drop 走条内
  // 反馈，事件虽也到达但 toast 渲染在隐藏面板里自然不可见，零害）
  useEffect(() => {
    const un = listen<string>("zap://stage-drop-error", (e) => {
      toast.error(e.payload);
    });
    return () => {
      un.then((f) => f());
    };
  }, []);

  // 普通域搜索（账号库保护域下不生效；万能输入框识别与工具入口条目
  // 由后端 probe/entry 在 search 结果里置顶返回，前端无感知）。
  // #22：可见性/保护域门控 + requestId 代次守卫；清空 query（含隐藏）或变更时
  // cleanup 立即失效旧请求与慢批，旧回执不得覆盖新词
  useEffect(() => {
    if (isVault || !panelVisible) return;
    let cancelled = false;
    const q = query.trim();
    // 呼出/切回主视图的空查询首帧不等防抖；键入查询仍 80ms（P95 口径不含）
    const delay = q === "" ? 0 : 80;
    const timer = setTimeout(() => {
      if (cancelled) return;
      // Everything 安装占位期间不覆盖占位行（与旧 shown 显式搜索守卫一致）
      if (q === "" && busyRef.current) return;
      startSearchRequest(q, { recordPerf: true, guardQuery: true });
    }, delay);
    return () => {
      cancelled = true;
      clearTimeout(timer);
      invalidateMainSearch();
    };
  }, [
    query,
    isVault,
    panelVisible,
    shownTick,
    indexReadyTick,
    startSearchRequest,
    invalidateMainSearch,
  ]);

  // 结果 DOM commit：layout effect 在 React 提交后同步跑，与 e2e「末键后首个
  // commit」口径一致；dev-only 控制台输出，不上送、不改生产行为
  useLayoutEffect(() => {
    const t = pendingPerfRef.current;
    if (!t) return;
    pendingPerfRef.current = null;
    t.t2 = performance.now();
    if (import.meta.env.DEV) console.info(formatSearchPerf(t));
  }, [items]);

  const activate = useCallback((item: SearchItem) => {
    // 打开失败后端不收面板：这里 toast 报因，用户可另选条目
    invoke("open_item", { item })
      .then(() => {
        // 剪贴板条目的可见反馈：自动粘贴开启时面板已收（toast 随窗口不可见，
        // 无代价）；关闭时回填是静默的，用户感知为「点了没反应」
        if (item.kind === "clip" || item.kind === "clipimg") {
          toast.success("已复制到剪贴板，可粘贴");
        }
      })
      .catch((e) => {
        toast.error("打开失败：" + String(e));
      });
  }, []);

  /// 条目次级操作（键盘触发与右键菜单共用）：
  /// admin=管理员运行 / reveal=所在文件夹 / copy_path=复制路径或链接 /
  /// clip_copy=剪贴板条目仅复制 / close_window=关闭窗口。
  /// 按 kind 限权；后端 .lnk 解析对 recent 同样生效（指针→真实目标）
  const secondaryAction = useCallback(
    async (
      action:
        | "admin"
        | "reveal"
        | "copy_path"
        | "clip_copy"
        | "close_window",
      it: SearchItem | undefined
    ) => {
      if (!it) return;
      const allow: Record<typeof action, string[]> = {
        admin: ["app"],
        reveal: ["app", "file", "folder", "recent"],
        copy_path: ["app", "file", "folder", "recent", "web", "url"],
        clip_copy: ["clip"],
        close_window: ["win"],
      };
      if (!allow[action].includes(it.kind)) return;
      try {
        const target =
          action === "clip_copy"
            ? it.id.replace(/^clip:/, "")
            : it.target;
        await invoke("secondary_action", { action, target });
        if (action === "copy_path" || action === "clip_copy")
          toast.success("已复制");
      } catch (e) {
        toast.error(String(e));
      }
    },
    []
  );

  // ---------- 应用设置 / 自动更新 ----------
  // 设置页视图与更新状态机各自成模块（views/SettingsView、views/useUpdater）；
  // 这里只持视图开关与动作入口。更新 hook 挂在 AppView：启动静默检查不依赖设置页
  const updater = useUpdater();

  const openSettings = useCallback(() => {
    // 释放视图残留的 hold（中转站视图经托盘/Ctrl+, 进设置时不能带着幽灵 hold；
    // 更新下载等自持 hold 的流程有自己的 finally 兜底，此处释放无冲突）
    void invoke("set_hold_panel", { hold: false }).catch(() => {});
    setView({ kind: "settings" });
  }, []);

  const closeSettings = useCallback(() => {
    void invoke("set_hold_panel", { hold: false }).catch(() => {});
    setView({ kind: "main" });
    setTimeout(() => inputRef.current?.focus(), 30);
  }, []);

  useEffect(() => {
    const un = listen("zap://open-settings", () => {
      openSettings();
    });
    return () => {
      un.then((f) => f());
    };
  }, [openSettings]);

  // Ctrl+, 打开设置（窗口捕获，全视图可用）：子页面原先进不了设置（面板
  // onKeyDown 只在 main 视图生效），只能先 Esc 回主面板。设置页内重复触发
  // 按 no-op 跳过；热键录制态不冲突（, 不是可录键，录制监听只认可录键名）。
  // 依赖数组固定 [openSettings]（稳定），view.kind 经 viewKindRef 读——
  // 与 ctxMenu/mergeMode 键盘面不同，本监听全视图常开没有休眠态，无依赖
  // 重挂等于每击键 remove+add
  useEffect(() => {
    viewKindRef.current = view.kind;
  }, [view.kind]);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!e.ctrlKey || e.key !== ",") return;
      e.preventDefault();
      e.stopPropagation();
      if (viewKindRef.current !== "settings") openSettings();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [openSettings]);

  /// 账号库列表重拉（pin/delete/表单收尾后）：响应回来时关键词已变（用户
  /// 继续输入）则丢弃，交还给账号库搜索 effect 的正常刷新链路。
  // ---------- 账号库域动作（评审 P1-19 抽离至 plugins/vault/useVaultActions）：
  // refreshVault 与全部读写动作收拢进 hook，App 根降为装配层——actions 对象、
  // Alt 键盘面、右键分发、子页面 props 全部引用返回值
  const vault = useVaultActions({
    view,
    setView,
    setItems,
    setActive,
    setQuery,
    vaultTermRef,
    inputRef,
  });

  // Alt+6：取完整记录并打开编辑表单（密码明文预填，留空保存 = 保持不变）
  // ——startEdit 已抽离至 useVaultActions（vault.startEdit）；
  // feedback/closeDetail/openDetail/openDeleteConfirm/copyField/pinCurrent/
  // deleteCurrent/editCurrent 同批抽离（vault.xxx），域内反馈统一 toast

  /// 固定后的列表重拉（clipPin 与图片预览面板共用）：按当前词发起新请求，
  /// 旧请求与旧慢批随代次失效；重拉期间词已变则丢弃（交还给搜索 effect）
  const repullClips = useCallback(() => {
    const q = queryRef.current.trim();
    startSearchRequest(q, { recordPerf: false, guardQuery: true });
  }, [startSearchRequest]);

  /// 剪贴板固定/取消固定（文本与图片条目共用）：行号统一取自 target（clipRowId，
  /// 两 kind 线协议同构）。固定项置顶/取消复位靠重拉，且图片条目必须走
  /// clipimg_pin 直连图片表——clip_pin 文本表先命中，两表自增行号撞号时
  /// 会固定到同号的文本行
  const clipPin = useCallback(
    async (item: SearchItem) => {
      const isImg = item.kind === "clipimg";
      const id = clipRowId(item);
      if (Number.isNaN(id)) return;
      try {
        await invoke<boolean>(isImg ? "clipimg_pin" : "clip_pin", { id });
        repullClips();
      } catch (e) {
        toast.error("固定失败：" + String(e));
      }
    },
    [repullClips]
  );

  /// 删除单条剪贴板条目（右键菜单，文本与图片通用）：完整条目 id（clip:123 /
  /// clipimg:45）后端按前缀分流两表（撞号陷阱同 clipimg_pin）。敏感内容误
  /// 入库的单条补救（评审 P1-09），固定条目也可删（用户意图优先）
  const clipDelete = useCallback(
    async (item: SearchItem) => {
      try {
        const ok = await invoke<boolean>("clip_delete", { id: item.id });
        if (ok) {
          toast.success("已删除");
          repullClips();
        } else {
          toast.error("该条已被清理");
        }
      } catch (e) {
        toast.error(String(e));
      }
    },
    [repullClips]
  );

  // 右键菜单键盘面挂窗口捕获——模式化键盘面纪律第四次收口：菜单项是真实
  // button，点击执行后按钮卸载焦点掉 body，面板 onKeyDown 收不到任何键
  // （2026-10-22 表单 Esc / 2026-10-28 合并模式 / 2026-10-28 StageView 同根因）。
  // 定义顺序必须在合并捕获之前：两监听同为 window capture，先注册者先拦，
  // Esc 由这里关菜单并 stopPropagation，合并面不再重复处理。
  // 菜单存活时：Esc=关菜单；方向键/Enter 在菜单 DOM 之外一律拦下——不该穿透
  // 菜单去操作被遮挡的列表行；焦点在菜单项内时放行（Enter 原生 click）。
  // isComposing 卫兵挡 IME。view 非 main 时菜单 DOM 已卸载，顺手清 state
  // 防「回主面板时菜单复活」；不传依赖数组每次渲染重挂保闭包新鲜
  useEffect(() => {
    if (!ctxMenu) return;
    if (view.kind !== "main") {
      setCtxMenu(null);
      return;
    }
    const onKey = (e: KeyboardEvent) => {
      if (e.isComposing) return;
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        setCtxMenu(null);
        // 关菜单回焦输入框（R3 P1）：菜单项聚焦后关闭否则焦点掉 body
        setTimeout(() => inputRef.current?.focus(), 0);
        return;
      }
      const inMenu =
        e.target instanceof HTMLElement &&
        e.target.closest("[data-ctx-menu]") !== null;
      if (
        !inMenu &&
        (e.key === "Enter" || e.key === "ArrowDown" || e.key === "ArrowUp")
      ) {
        e.preventDefault();
        e.stopPropagation();
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  });

  // ---------- 剪贴板合并粘贴（hook 化，审计 F3）：状态/动作/键盘面内聚 useMergeMode ----------
  const merge = useMergeMode({
    isVault,
    view,
    items,
    active,
    setActive,
    kbNavRef,
  });
  const mergeReset = merge.resetMerge;

  /// 工作台进入：按条目 target 定内容源——q = 万能输入框识别（携带当前
  /// 搜索词全文）、entry = 搜索入口（空内容等待粘贴）、数字 = 剪贴板行号回查；
  /// backQuery 记下返回词，Esc 退出时恢复主搜索现场
  const openWorkbench = useCallback((kind: "json" | "tool", it: SearchItem) => {
    const backQuery = queryRef.current;
    const source: WorkbenchSource =
      it.target === "q"
        ? { kind: "text", text: queryRef.current }
        : it.target === "entry"
          ? { kind: "empty" }
          : { kind: "clip", rowid: Number(it.target) };
    if (source.kind === "clip" && Number.isNaN(source.rowid)) return;
    setView(
      kind === "json"
        ? { kind: "json", source, backQuery }
        : { kind: "tool", source, backQuery }
    );
  }, []);

  /// 工作台退出（Esc / 返回按钮共用）：回主面板并恢复进入前的搜索词
  const closeWorkbench = useCallback((backQuery: string) => {
    setView({ kind: "main" });
    setQuery(backQuery);
    setTimeout(() => inputRef.current?.focus(), 30);
  }, []);

  /// 端口工作台进入：target "all" = 全量列表，数字串 = 预置端口过滤。
  /// 不改 openWorkbench（其内容源是 text/clip/empty），单独装配视图；
  /// backQuery 沿用工作台返回语义，Esc 回主面板恢复进入前搜索词。
  const openPorts = useCallback((it: SearchItem) => {
    setView({
      kind: "port",
      port: initialPortOf(it.target),
      backQuery: queryRef.current,
    });
  }, []);

  // ---------- 图片预览面板 ----------
  // 右键「预览大图」入口（Enter 保留回贴不占——粘贴是图片条目的第一动作）：
  // 行号寻址在 target（clipRowId，与文本 clip 同构）；
  // 面板内粘贴/仅复制/另存为/固定，Esc 经 closeWorkbench 回列表恢复搜索词
  const openClipImagePreview = useCallback((it: SearchItem) => {
    const rowid = clipRowId(it);
    if (Number.isNaN(rowid)) return;
    setView({ kind: "clipimg", rowid, backQuery: queryRef.current });
  }, []);

  // ---------- 中转站 ----------
  /// 搜索结果右键「放入中转站」：失败明细由 stage_add 返回，这里只报成败
  const stageAdd = useCallback(async (it: SearchItem) => {
    try {
      const r = await invoke<{
        added: number;
        total: number;
        failed: string[];
      }>("stage_add", { paths: [it.target] });
      if (r.failed.length > 0) {
        toast.error(r.failed[0]);
      } else if (r.added === 0) {
        toast.success(`已在中转站（已置顶）· 共 ${r.total} 条`);
      } else {
        toast.success(`已放入中转站 · 共 ${r.total} 条`);
      }
    } catch (e) {
      toast.error(String(e));
    }
  }, []);

  /// 右键菜单动作分发（自 JSX 内联 if-else 链抽出，审计 F2）：菜单展示层
  /// 在 ResultsContextMenu，这里只收动作名
  const runCtxAction = useCallback(
    (act: string, item: SearchItem) => {
      if (act === "stage_add") void stageAdd(item);
      else if (act === "clip_pin") void clipPin(item);
      else if (act === "clip_delete") void clipDelete(item);
      else if (act === "clipimg_preview") openClipImagePreview(item);
      // vault 域（评审 P1-04）：与 Alt 快捷键同一 vault_action 分发
      else if (act === "vault_reveal") void vault.vaultAction(item, "reveal");
      else if (act === "vault_url") void vault.vaultAction(item, "url");
      else if (act === "vault_edit") void vault.startEdit(item);
      else if (act === "vault_pin") void vault.vaultAction(item, "pin");
      else if (act === "vault_delete") void vault.openDeleteConfirm(item);
      else void secondaryAction(
        act as "admin" | "reveal" | "copy_path" | "clip_copy" | "close_window",
        item
      );
    },
    [stageAdd, clipPin, clipDelete, openClipImagePreview, vault.vaultAction, vault.startEdit, vault.openDeleteConfirm, secondaryAction]
  );

  /// 行右键入口（ResultsList 行 memo 的稳定引用）：有右键动作的 kind 弹
  /// 次级操作菜单；其余只压掉 WebView 默认菜单
  const onRowContext = useCallback((e: React.MouseEvent, it: SearchItem) => {
    e.preventDefault();
    if ((kindUi(it.kind)?.ctxActions?.length ?? 0) > 0) {
      setCtxMenu({ x: e.clientX, y: e.clientY, item: it });
    }
  }, []);

  /// 拖拽出意图判定入口（行 memo 的稳定引用）：仅内容域（clip 文本/图片），
  /// 其余 kind（app/web/stage 入口等）语义不成立不绑；mergeMode 下整体禁用
  /// ——该模式 click=勾选切换，拖动的 trailing click 会变成隐形勾选（R02-P4）
  const onRowDragOut = useMemo(() => {
    if (merge.mergeMode) return null;
    return (e: React.MouseEvent, it: SearchItem) => {
      const rowid = clipRowId(it);
      if (Number.isNaN(rowid)) return;
      startDragOut(e, it.kind === "clipimg" ? "clipimg" : "clip", rowid);
    };
  }, [merge.mergeMode]);

  // ---------- 统一条目分发 ----------
  // Enter 与点击共用：伪条目（新增/导入）→ 注册表 activate → 默认 openExternal。
  // kind 行为收敛在 plugins/registry.tsx，这里只接装配，不写 kind 特判
  const actions: ItemActions = useMemo(() => ({
    openVaultDetail: (it) => void vault.openDetail(it),
    openJson: (it) => openWorkbench("json", it),
    openTool: (it) => openWorkbench("tool", it),
    openPort: (it) => openPorts(it),
    runCommand: (target) => {
      const gen = setupAbortRef.current;
      void runCommand(target, {
        busyRef,
        setBusy,
        setItems,
        isStale: () => setupAbortRef.current !== gen,
      } satisfies CommandCtx);
    },
    openExternal: activate,
    vaultPin: (it) => void vault.vaultAction(it, "pin"),
    clipPin: (it) => void clipPin(it),
    openStage: () => void openStage(),
    openClipImagePreview: openClipImagePreview,
  }), [activate, vault.openDetail, vault.vaultAction, clipPin, openStage, openClipImagePreview, openWorkbench, openPorts]);

  const runItem = useCallback(
    (it: SearchItem | undefined) => {
      if (!it || busyRef.current) return;
      // 合并粘贴模式：点击文本剪贴板条目 = 勾选/取消（保序），不打开、不触发
      // 分发；放在同条目去重之前——快速二连点取消勾选不能被双击防抖吞掉。
      // 非 clip 行禁用（评审 P1-05）：合并模式「点=选」的心智下，误点非 clip
      // 行直接启动应用/打开文件是真实副作用——禁用态由渲染层降透明度提示，
      // 这里静默忽略
      if (merge.mergeMode && it.kind === "clip") {
        merge.toggleClipSelection(it);
        return;
      }
      if (merge.mergeMode) return;
      // 同一条目 300ms 内去重：双击行（Explorer 迁移习惯）= 两次 click，
      // 文件/应用类会 ShellExecute 两次开两份；Enter 连击同理
      const now = performance.now();
      if (
        now - lastRunRef.current.t < 300 &&
        lastRunRef.current.key === it.id
      ) {
        return;
      }
      lastRunRef.current = { t: now, key: it.id };
      // 分发决策收敛在 plugins/dispatch.ts（纯函数，可单测）；这里只执行
      const route = routeItem(it);
      switch (route.type) {
        case "form-add":
          setView({ kind: "form", data: { ...EMPTY_FORM } });
          return;
        case "import":
          setView({ kind: "import" });
          return;
        case "activate":
          // 路由保证 activate 存在（dispatch.ts 契约，有单测锁定）
          route.ui.activate!(it, actions);
          return;
        case "external":
          activate(it);
          return;
        case "none":
          return;
      }
    },
    // actions 引用稳定的 useState setter / useCallback 闭包，逐项列出即可
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [activate, vault.openDetail, vault.vaultAction, merge.mergeMode]
  );

  // 表单数据更新器：与旧 setForm 同签名（Dispatch<SetStateAction<AccountForm|null>>），
  // VaultFormView 的受控接口不变；置 null 视为关表单回主面板
  const updateFormData = useCallback(
    (action: React.SetStateAction<AccountForm | null>) => {
      setView((v) => {
        if (v.kind !== "form") return v;
        const next =
          typeof action === "function"
            ? (action as (prev: AccountForm) => AccountForm | null)(v.data)
            : action;
        return next === null ? { kind: "main" } : { ...v, data: next };
      });
    },
    []
  );

  // 表单保存/取消、导入收尾（formSaved/cancelForm/importDone）已随 vault 域
  // 动作抽离至 useVaultActions（vault.xxx）

  const closeImport = useCallback(() => {
    setView({ kind: "main" });
    setTimeout(() => inputRef.current?.focus(), 30);
  }, []);

  const onKeyDown = (e: React.KeyboardEvent) => {
    // 各子页面的 Esc 已由其自身 useEscCapture（窗口捕获）处理；右键菜单的
    // Esc/方向键/Enter 已由 ctxMenu 窗口捕获独占（互斥显式化：面板 onKeyDown
    // 不再接菜单语义——焦点掉 body 后它收不到任何键，是 2026-10-22 以来的
    // 三次键盘面事故同根因）。这里只剩主面板自身的导航键——view 非 main 时
    // 子页面自持，直接放行
    if (view.kind !== "main") return;

    // 条目次级操作（普通域）：Ctrl+Shift+Enter 管理员 / Ctrl+Enter 所在文件夹 /
    // Ctrl+Shift+C 复制路径。账号库域不响应，次级动作按 kind 限权
    if (!isVault && e.ctrlKey && e.key === "Enter") {
      e.preventDefault();
      if (e.shiftKey) void secondaryAction("admin", items[active]);
      else void secondaryAction("reveal", items[active]);
      return;
    }
    if (
      !isVault &&
      e.ctrlKey &&
      e.shiftKey &&
      (e.key === "c" || e.key === "C")
    ) {
      e.preventDefault();
      void secondaryAction("copy_path", items[active]);
      return;
    }

    if (isVault) {
      // 保护域动作组：Alt+1 网址 / Alt+2 密码 / Alt+3 删除 / Alt+4 查看 / Alt+5 置顶 / Alt+6 编辑
      if (e.altKey && ["1", "2", "3", "4", "5", "6"].includes(e.key)) {
        e.preventDefault();
        const it = items[active];
        if (!it || it.kind !== "vault") return;
        if (e.key === "1") vault.vaultAction(it, "url");
        if (e.key === "2") vault.vaultAction(it, "password");
        // 删除是保护域里唯一的破坏性操作：不直接删，打开详情页的确认删除条
        if (e.key === "3") void vault.openDeleteConfirm(it);
        if (e.key === "4") vault.vaultAction(it, "reveal");
        if (e.key === "5") vault.vaultAction(it, "pin");
        if (e.key === "6") void vault.startEdit(it);
        return;
      }
      if (e.key === "Enter") {
        e.preventDefault();
        runItem(items[active]);
        return;
      }
      // Esc 落到下方通用导航
    }

    if (e.key === "ArrowDown") {
      e.preventDefault();
      kbNavRef.current = true;
      setActive((a) => Math.min(a + 1, Math.max(items.length - 1, 0)));
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      kbNavRef.current = true;
      setActive((a) => Math.max(a - 1, 0));
    } else if (e.key === "Enter") {
      e.preventDefault();
      runItem(items[active]);
    } else if (e.key === "Escape") {
      // 渐进式退出：有词清词（账号库下即退回主面板），空了才收起面板
      e.preventDefault();
      if (query.trim()) {
        setQuery("");
      } else {
        invoke("hide_panel");
      }
    }
  };

  // ---------- 子页面渲染（view 状态机分发） ----------
  // 分支体搬到 views/SubViews.tsx（P3.5 第一步）：纯渲染外移，普通函数返回
  // element，不新增 fiber 层级；focusPanelRef / Esc 栈 / 键盘面仍由 AppView 持有
  const subView = renderSubViews({
    view,
    vault,
    updater,
    focusRef: focusPanelRef,
    setForm: updateFormData,
    closeImport,
    closeSettings,
    closeStage,
    closeWorkbench,
    repullClips,
  });
  if (subView) return subView;

  // ---------- 主面板 ----------
  return (
    <div
      ref={panelRef}
      className={"zap-panel zap-panel-in" + (isVault ? " vault" : "")}
    >
      <div className="zap-input-row">
        <span className="zap-logo">
          {isVault ? (
            <Lock className="size-3.5 text-primary-foreground" />
          ) : (
            <Zap className="size-3.5 text-primary-foreground" />
          )}
        </span>
        {isVault && (
          <span className="zap-vault-tag zap-vault-tag-pill">账号库</span>
        )}
        <input
          ref={inputRef}
          autoFocus
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={onKeyDown}
          // combobox 语义（2026-11-04 评审 R3 P1）：免焦点 UI 的键盘面在
          // window 捕获里，DOM 侧把 active state 翻译成 activedescendant
          role="combobox"
          aria-expanded="true"
          aria-controls="zap-results"
          aria-activedescendant={
            items.length > 0 && active >= 0 ? `zap-row-${active}` : undefined
          }
          aria-label={isVault ? "搜索账号" : "搜索"}
          placeholder={
            isVault ? "搜索账号…" : "搜索应用、文件、窗口、剪贴板…粘贴内容自动识别"
          }
          spellCheck={false}
        />
        <Button
          variant="ghost"
          size="icon"
          className="zap-gear size-7 text-muted-foreground/70 hover:text-foreground"
          title="设置（Ctrl+,）"
          // icon-only 按钮的名称不能只靠 title（R3 P2：title 优先级最低，
          // 各 SR 读法不一致）
          aria-label="设置（Ctrl+,）"
          onClick={openSettings}
        >
          <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
            <path d="M19.14 12.94c.04-.3.06-.61.06-.94 0-.32-.02-.64-.07-.94l2.03-1.58a.49.49 0 0 0 .12-.61l-1.92-3.32a.49.49 0 0 0-.59-.22l-2.39.96c-.5-.38-1.03-.7-1.62-.94l-.36-2.54a.48.48 0 0 0-.48-.41h-3.84c-.24 0-.43.17-.47.41l-.36 2.54c-.59.24-1.13.57-1.62.94l-2.39-.96a.49.49 0 0 0-.59.22L2.74 8.87c-.12.21-.08.47.12.61l2.03 1.58c-.05.3-.09.63-.09.94s.02.64.07.94l-2.03 1.58a.49.49 0 0 0-.12.61l1.92 3.32c.12.22.37.29.59.22l2.39-.96c.5.38 1.03.7 1.62.94l.36 2.54c.05.24.24.41.48.41h3.84c.24 0 .44-.17.47-.41l.36-2.54c.59-.24 1.13-.56 1.62-.94l2.39.96c.22.08.47 0 .59-.22l1.92-3.32a.49.49 0 0 0-.12-.61l-2.01-1.58zM12 15.6A3.6 3.6 0 1 1 12 8.4a3.6 3.6 0 0 1 0 7.2z" />
          </svg>
        </Button>
      </div>
      <ResultsList
        items={items}
        active={active}
        isVault={isVault}
        indexing={indexWarming && !isVault}
        mergeMode={merge.mergeMode}
        mergeSel={merge.mergeSel}
        resultsRef={resultsRef}
        activeItemRef={activeItemRef}
        iconFor={iconFor}
        onHover={setActive}
        onRun={runItem}
        onContext={onRowContext}
        onDragOut={onRowDragOut}
        actions={actions}
      />
      {ctxMenu && (
        <ResultsContextMenu
          menu={ctxMenu}
          onClose={() => setCtxMenu(null)}
          onAction={(act) => runCtxAction(act, ctxMenu.item)}
        />
      )}
      <ToolDock entries={dock} onRun={runItem} />
      <PanelFooter
        isVault={isVault}
        mergeMode={merge.mergeMode}
        mergeSelected={merge.mergeSel.length}
        hasClipItems={items.some((x) => x.kind === "clip")}
        onMergeGo={() => void merge.performMergePaste()}
        onToggleMerge={merge.toggleMerge}
      />
    </div>
  );
}

/// 统一外壳：Tooltip 必须在 Provider 内（否则 Radix 抛错导致整页白屏），
/// Toaster 承载全局反馈动效；放在最外层可一次覆盖所有视图。
function App() {
  return (
    <ErrorBoundary>
      <TooltipProvider>
        <AppView />
        <Toaster />
      </TooltipProvider>
    </ErrorBoundary>
  );
}

export default App;
