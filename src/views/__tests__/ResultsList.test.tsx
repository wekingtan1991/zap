import { describe, expect, it } from "vitest";
import { createRef } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import type { ItemActions } from "@/plugins/registry";
import type { SearchItem } from "@/plugins/types";
import { ResultsList } from "../ResultsList";

const noop = () => {};
const actions = new Proxy({}, { get: () => noop }) as unknown as ItemActions;
const mkRef = () => createRef<HTMLDivElement>();

const baseProps = {
  items: [] as SearchItem[],
  active: 0,
  isVault: false,
  mergeMode: false,
  mergeSel: [] as number[],
  resultsRef: mkRef(),
  activeItemRef: mkRef(),
  onHover: noop,
  onRun: noop,
  onContext: noop,
  onDragOut: null,
  iconFor: () => undefined,
  actions,
};

const render = (over: Partial<Parameters<typeof ResultsList>[0]> = {}) =>
  renderToStaticMarkup(<ResultsList {...baseProps} {...over} />);

describe("ResultsList 空态（#23 索引中）", () => {
  it("应用索引 warming 且无结果时提示「索引中」", () => {
    const html = render({ indexing: true });
    expect(html).toContain("索引中");
    expect(html).not.toContain("开始输入，即时搜索");
  });

  it("索引就绪后的空态仍是引导输入", () => {
    const html = render({ indexing: false });
    expect(html).toContain("开始输入，即时搜索");
    expect(html).not.toContain("索引中");
  });

  it("账号库空态不受 warming 影响", () => {
    const html = render({ indexing: true, isVault: true });
    expect(html).toContain("没有匹配的账号");
    expect(html).not.toContain("索引中");
  });

  it("已有结果条目时不显示空态", () => {
    const html = render({
      indexing: true,
      items: [
        {
          id: "apps:1",
          title: "记事本",
          subtitle: "C:\\Windows\\notepad.exe",
          kind: "app",
          target: "C:\\Windows\\notepad.exe",
          score: 1,
        },
      ],
    });
    expect(html).toContain("记事本");
    expect(html).not.toContain("索引中");
  });
});
