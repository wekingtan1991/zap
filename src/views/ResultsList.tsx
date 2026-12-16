/// 结果列表（自 App.tsx 拆出，审计 F4）：滚动容器 + 空态 + 行渲染。
/// 行 memo 化：hover 改 active 此前整列表重渲，行 props 全稳定后每次
/// hover 只重渲新旧两行（onHover/onRun/onContext/activeItemRef 均稳定引用，
/// actions 由父级 useMemo）。key 用条目 id（评审 P2-11）
import React, { type RefObject } from "react";
import { Loader2, Lock, Pin, Search } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { kindUi, type ItemActions } from "@/plugins/registry";
import { isPinned, clipRowId, type SearchItem } from "@/plugins/types";

interface RowProps {
  it: SearchItem;
  index: number;
  isActive: boolean;
  /// 合并模式的非 clip 行禁用态（评审 P1-05）
  mergeDisabled: boolean;
  /// 合并模式下渲染行尾勾选框（仅文本剪贴板条目）
  showMergeCheck: boolean;
  /// 该行已被勾选（勾选框点亮）
  mergeChecked: boolean;
  activeItemRef: RefObject<HTMLDivElement | null>;
  onHover: (i: number) => void;
  onRun: (it: SearchItem) => void;
  onContext: (e: React.MouseEvent, it: SearchItem) => void;
  /// 拖拽出意图判定入口（App 层按 kind 过滤 + mergeMode 禁用；缺省 = 该行不可拖出）
  onDragOut: ((e: React.MouseEvent, it: SearchItem) => void) | null;
  /// 图标解析：随条目的 data URL 优先，apps 段按 iconKey 读会话缓存；
  /// 未命中返回 undefined 渲染退回角标。父级以 iconTick 翻新引用触发行重渲
  iconFor: (it: SearchItem) => string | undefined;
  actions: ItemActions;
}

const ResultRow = React.memo(function ResultRow({
  it,
  index,
  isActive,
  mergeDisabled,
  showMergeCheck,
  mergeChecked,
  activeItemRef,
  onHover,
  onRun,
  onContext,
  onDragOut,
  iconFor,
  actions,
}: RowProps) {
  const ui = kindUi(it.kind);
  const iconUrl = iconFor(it);
  return (
    <div
      ref={isActive ? activeItemRef : undefined}
      id={`zap-row-${index}`}
      role="option"
      // 合并模式下选中语义让位给勾选（R3 P3）：active 高亮由输入框的
      // aria-activedescendant 表达，两态不冲突
      aria-selected={showMergeCheck ? mergeChecked : isActive}
      aria-disabled={mergeDisabled || undefined}
      className={
        "zap-item" +
        (isActive ? " active" : "") +
        // 合并模式的非 clip 行禁用态（评审 P1-05）：点=选 心智下
        // 非目标行降透明度并吞点击，防误启动/误打开
        (mergeDisabled ? " merge-disabled" : "")
      }
      onMouseEnter={() => onHover(index)}
      onClick={() => onRun(it)}
      onContextMenu={(e) => onContext(e, it)}
      onMouseDown={(e) => onDragOut?.(e, it)}
    >
      {/* 行首类型胶囊列：常驻渲染统一行首视觉——图标行胶囊+图标并存，
          无图标行（剪贴板文本等）胶囊独占槽位；分类色承担扫视辨识 */}
      <Badge variant={ui?.badge ?? "secondary"} className="zap-kind">
        {ui?.label ?? it.kind}
      </Badge>
      {iconUrl && (
        <img className="zap-ico" src={iconUrl} alt="" draggable={false} />
      )}
      <div className="zap-texts">
        <div className="zap-title">
          {isPinned(it) && <Pin className="zap-title-pin size-3" />}
          {it.title.replace(/^📌 /, "")}
        </div>
        {it.subtitle && <div className="zap-sub">{it.subtitle}</div>}
      </div>
      {/* 合并模式：文本剪贴板条目行尾勾选框，点选顺序即拼接顺序 */}
      {showMergeCheck && (
        <span
          className={"zap-merge-check" + (mergeChecked ? " on" : "")}
          aria-hidden="true"
        >
          ✓
        </span>
      )}
      {ui?.rowAction?.(it, actions)}
    </div>
  );
});

interface Props {
  items: SearchItem[];
  active: number;
  isVault: boolean;
  /// 应用索引仍在首扫（#23 warming）：空结果时提示「索引中」而非「开始输入」
  indexing?: boolean;
  mergeMode: boolean;
  mergeSel: number[];
  /// 滚动容器 ref（父级 query 变化回滚顶部）与 active 行 ref（键盘导航
  /// 滚动补位）都归父级的 effect 消费，经 props 下挂
  resultsRef: RefObject<HTMLDivElement | null>;
  activeItemRef: RefObject<HTMLDivElement | null>;
  onHover: (i: number) => void;
  onRun: (it: SearchItem) => void;
  onContext: (e: React.MouseEvent, it: SearchItem) => void;
  /// 拖拽出意图判定入口；null = 整列表禁用（mergeMode），行不绑 mousedown
  onDragOut: ((e: React.MouseEvent, it: SearchItem) => void) | null;
  /// 图标解析（apps 段按需传输的缓存读口，见 lib/iconCache）
  iconFor: (it: SearchItem) => string | undefined;
  actions: ItemActions;
}

export function ResultsList({
  items,
  active,
  isVault,
  indexing = false,
  mergeMode,
  mergeSel,
  resultsRef,
  activeItemRef,
  iconFor,
  onHover,
  onRun,
  onContext,
  onDragOut,
  actions,
}: Props) {
  return (
    <div
      className="zap-results"
      ref={resultsRef}
      // combobox 的列表语义（2026-11-04 评审 R3 P1）：免焦点 UI 下键盘面
      // 走 window 捕获，DOM 侧以 listbox/option + activedescendant 补位
      role={items.length > 0 ? "listbox" : undefined}
      aria-label={isVault ? "账号搜索结果" : "搜索结果"}
    >
      {items.length === 0 ? (
        <div className="zap-empty">
          <span className="zap-empty-ico">
            {isVault ? (
              <Lock className="size-5" />
            ) : indexing ? (
              <Loader2 className="size-5 animate-spin" />
            ) : (
              <Search className="size-5" />
            )}
          </span>
          <span className="zap-empty-title">
            {isVault
              ? "没有匹配的账号"
              : indexing
                ? "应用索引中…"
                : "开始输入，即时搜索"}
          </span>
          <span className="zap-empty-sub">
            {isVault
              ? "换个关键词，或清空后按 Enter 新增账号"
              : indexing
                ? "首次启动正在扫描开始菜单，稍候即可搜索应用"
                : "应用 · 文件 · 窗口 · 剪贴板 · 最近使用"}
          </span>
        </div>
      ) : (
        items.map((it, i) => (
          <ResultRow
            key={it.id}
            it={it}
            index={i}
            isActive={i === active}
            mergeDisabled={mergeMode && it.kind !== "clip"}
            showMergeCheck={mergeMode && it.kind === "clip"}
            mergeChecked={mergeSel.includes(clipRowId(it))}
            activeItemRef={activeItemRef}
            onHover={onHover}
            onRun={onRun}
            onContext={onContext}
            onDragOut={onDragOut}
            iconFor={iconFor}
            actions={actions}
          />
        ))
      )}
    </div>
  );
}
