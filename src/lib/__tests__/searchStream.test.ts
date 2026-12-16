import { describe, expect, it } from "vitest";
import type { SearchItem } from "@/plugins/types";
import { mergeSearchPartial, type SearchViewState } from "../searchStream";

const item = (id: string): SearchItem => ({
  id,
  title: id,
  subtitle: "",
  kind: "app",
  target: id,
  icon: null,
  pinned: false,
  score: 100,
});

const itemsOf = (...ids: string[]) => ids.map(item);

describe("mergeSearchPartial（慢批按源位次插入）", () => {
  it("快批已有条目相对顺序不变，慢批按快照位次插入且不重复", () => {
    const state: SearchViewState = {
      items: itemsOf("probe", "app", "clip"),
      active: 0,
    };
    const snapshot = itemsOf("probe", "file", "app", "win", "clip");
    const next = mergeSearchPartial(state, snapshot);
    expect(next.items.map((x) => x.id)).toEqual([
      "probe",
      "file",
      "app",
      "win",
      "clip",
    ]);
    // 原 state 未被修改
    expect(state.items.map((x) => x.id)).toEqual(["probe", "app", "clip"]);
  });

  it("重复投递同一慢批幂等，无新条目时返回原引用", () => {
    const state: SearchViewState = {
      items: itemsOf("probe", "file"),
      active: 1,
    };
    const snapshot = itemsOf("probe", "file");
    expect(mergeSearchPartial(state, snapshot)).toBe(state);
    expect(mergeSearchPartial(state, [])).toBe(state);
  });

  it("快照与已有列表内部重复 id 都只保留一份", () => {
    const state: SearchViewState = {
      items: itemsOf("a", "b"),
      active: 0,
    };
    const snapshot = itemsOf("a", "x", "x", "b", "a", "y");
    const next = mergeSearchPartial(state, snapshot);
    expect(next.items.map((x) => x.id)).toEqual(["a", "x", "b", "y"]);
  });

  it("选中项按 id 保持：前插导致下标后移但选中的仍是同一条目", () => {
    const state: SearchViewState = {
      items: itemsOf("probe", "app"),
      active: 1,
    };
    const next = mergeSearchPartial(
      state,
      itemsOf("probe", "file_a", "file_b", "app")
    );
    expect(next.items.map((x) => x.id)).toEqual([
      "probe",
      "file_a",
      "file_b",
      "app",
    ]);
    expect(next.active).toBe(3);
    expect(next.items[next.active].id).toBe("app");
  });

  it("乱序到达的旧快照不丢新项，仍保持快照相对位次", () => {
    let state: SearchViewState = {
      items: itemsOf("probe", "fast"),
      active: 0,
    };
    // slow_b 先到（晚位次），随后 slow_a 到（前位次）
    state = mergeSearchPartial(
      state,
      itemsOf("probe", "fast", "slow_b")
    );
    expect(state.items.map((x) => x.id)).toEqual(["probe", "fast", "slow_b"]);
    state = mergeSearchPartial(
      state,
      itemsOf("probe", "slow_a", "fast", "slow_b")
    );
    expect(state.items.map((x) => x.id)).toEqual([
      "probe",
      "slow_a",
      "fast",
      "slow_b",
    ]);
  });

  it("空快批收到慢批时直接生成列表并保持 active 合法", () => {
    let state: SearchViewState = { items: [], active: 0 };
    state = mergeSearchPartial(state, itemsOf("file", "app"));
    expect(state.items.map((x) => x.id)).toEqual(["file", "app"]);
    expect(state.active).toBe(0);
  });
});
