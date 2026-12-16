// 流式搜索结果合并（#22）：快批先渲染，慢源补发按源位次整段插入。
// 纯函数无副作用，供 App 与单测共用。

import type { SearchItem } from "@/plugins/types";

export interface SearchPartialPayload {
  requestId: number;
  source: string;
  items: SearchItem[];
}

export interface SearchViewState {
  items: SearchItem[];
  active: number;
}

/**
 * 将慢批完整快照按快照位次并入当前列表：
 * - 只插入尚未出现的 id（快照内部与已有列表都去重）；
 * - 新条目插在首个「快照位次更靠后（或不在快照中）」的已有条目之前，
 *   没有则尾插——已有条目相对顺序不变，新条目保持快照中的先后；
 * - 选中项按 item.id 追踪，不随插入导致的 index 变化而漂移；
 * - 没有任何新条目时返回原 state 引用（避免无谓重渲）。
 */
export function mergeSearchPartial(
  state: SearchViewState,
  snapshot: readonly SearchItem[]
): SearchViewState {
  if (snapshot.length === 0) return state;
  const seen = new Set<string>();
  for (const it of state.items) seen.add(it.id);
  const incoming: SearchItem[] = [];
  for (const it of snapshot) {
    if (!it || seen.has(it.id)) continue;
    seen.add(it.id);
    incoming.push(it);
  }
  if (incoming.length === 0) return state;

  const rank = new Map<string, number>();
  snapshot.forEach((it, idx) => {
    if (it && !rank.has(it.id)) rank.set(it.id, idx);
  });

  const activeItem =
    state.active >= 0 && state.active < state.items.length
      ? state.items[state.active]
      : null;

  const result = [...state.items];
  for (const it of incoming) {
    const r = rank.get(it.id)!;
    let pos = result.length;
    for (let i = 0; i < result.length; i++) {
      const rr = rank.get(result[i].id);
      if (rr === undefined || rr > r) {
        pos = i;
        break;
      }
    }
    result.splice(pos, 0, it);
  }

  let active = state.active;
  if (activeItem) {
    const next = result.findIndex((it) => it.id === activeItem.id);
    active = next >= 0 ? next : 0;
  } else if (result.length > 0) {
    active = Math.min(Math.max(state.active, 0), result.length - 1);
  }

  return { items: result, active };
}
