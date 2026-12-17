/// 端口工作台分页组件测试（#26-B）：后端按页取、前端按页渲染、翻页回传偏移、
/// 过滤走服务端 query（不再前端拿全量再筛）。
import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast: { error: vi.fn(), success: vi.fn() } }));

// jsdom 无 ResizeObserver（虚拟列表用它跟视口高度）：给一个空实现即可——
// 测试只关心分页与请求参数，窗口尺寸由 clientHeight（jsdom 里恒为 0）兜底
beforeEach(() => {
  vi.stubGlobal(
    "ResizeObserver",
    class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  );
});

afterEach(() => {
  // vitest 未开 globals → RTL 的自动清理不会注册，DOM 会跨用例堆积
  cleanup();
  vi.unstubAllGlobals();
});

import { PortsWorkbench } from "../PortsWorkbench";
import type { PortEntry, PortPage } from "../types";

const mkRow = (port: number, pid: number): PortEntry => ({
  port,
  family: "IPv4",
  state: "LISTEN",
  localAddr: `127.0.0.1:${port}`,
  pid,
  processName: `app${pid}.exe`,
  processPath: "C:\\fake\\app.exe",
  startedAt: 1,
  protected: false,
});

/// 假后端：500 行总量，按 offset/limit 返回一页
const TOTAL = 500;
const mockBackend = () => {
  invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
    if (cmd !== "ports_list") return null;
    const limit = (args?.limit as number) ?? 200;
    const offset = (args?.offset as number) ?? 0;
    const rows = Array.from({ length: Math.max(0, Math.min(limit, TOTAL - offset)) }, (_, i) =>
      mkRow(offset + i + 1, offset + i + 1),
    );
    const page: PortPage = { rows, total: TOTAL, offset, limit };
    return page;
  });
};

const renderBench = () =>
  render(
    <PortsWorkbench initialPort={null} onBack={() => {}} focusRef={() => {}} />,
  );

const lastListArgs = () => {
  const calls = invoke.mock.calls.filter((c) => c[0] === "ports_list");
  return calls[calls.length - 1]?.[1] as Record<string, unknown>;
};

describe("端口工作台分页（#26-B）", () => {
  beforeEach(() => {
    invoke.mockReset();
    mockBackend();
  });

  it("首屏按后端分页取数：limit=200 offset=0，只渲染当前页", async () => {
    renderBench();
    await waitFor(() => expect(screen.getByText(/第 1\/3 页/)).toBeTruthy());
    expect(lastListArgs()).toMatchObject({ limit: 200, offset: 0 });
    // 只渲染可见窗口的行，不是整页 200 行
    expect(screen.getByText("app1.exe")).toBeTruthy();
  });

  it("翻页回传新的偏移，页码同步", async () => {
    renderBench();
    await waitFor(() => expect(screen.getByText(/第 1\/3 页/)).toBeTruthy());
    fireEvent.click(screen.getByLabelText("下一页"));
    await waitFor(() => expect(screen.getByText(/第 2\/3 页/)).toBeTruthy());
    expect(lastListArgs()).toMatchObject({ limit: 200, offset: 200 });
  });

  it("上一页在首页时禁用", async () => {
    renderBench();
    await waitFor(() => expect(screen.getByText(/第 1\/3 页/)).toBeTruthy());
    const prev = screen.getByLabelText("上一页") as HTMLButtonElement;
    expect(prev.disabled).toBe(true);
    fireEvent.click(screen.getByLabelText("下一页"));
    await waitFor(() => expect(screen.getByText(/第 2\/3 页/)).toBeTruthy());
    const prev2 = screen.getByLabelText("上一页") as HTMLButtonElement;
    expect(prev2.disabled).toBe(false);
  });

  it("文本过滤走服务端 query（不再前端筛全量），端口数字走后端 filter", async () => {
    renderBench();
    await waitFor(() => expect(screen.getByText(/第 1\/3 页/)).toBeTruthy());
    const input = screen.getByLabelText("过滤端口或进程") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "java" } });
    // 防抖 150ms 后才发请求
    await waitFor(
      () => expect(lastListArgs()?.query).toBe("java"),
      { timeout: 2000 },
    );
    expect(lastListArgs()?.filter).toBeNull();

    fireEvent.change(input, { target: { value: "8080" } });
    await waitFor(() => expect(lastListArgs()?.filter).toBe(8080), { timeout: 2000 });
    // 端口过滤时不再带文本 query（后端按端口精确过滤）
    expect(lastListArgs()?.query).toBeNull();
  });

  it("翻页后滚动位置回到顶部（否则新页只渲染尾部行、顶部大片空白）", async () => {
    const { container } = renderBench();
    await waitFor(() => expect(screen.getByText(/第 1\/3 页/)).toBeTruthy());
    // jsdom 无布局，scrollTop 写不进去——装个 setter 观察组件是否把它归零
    const body = container.querySelector(".zap-ports-body") as HTMLElement;
    let scrollTop = 128;
    Object.defineProperty(body, "scrollTop", {
      get: () => scrollTop,
      set: (v: number) => {
        scrollTop = v;
      },
      configurable: true,
    });
    fireEvent.click(screen.getByLabelText("下一页"));
    await waitFor(() => expect(screen.getByText(/第 2\/3 页/)).toBeTruthy());
    expect(scrollTop).toBe(0);
  });

  /// #26-B 验收口径：5000 行时前端不得一次渲染数千行——
  /// 虚拟列表只渲染视口窗口（jsdom 无布局，视口高 0 → 只剩上下文行）
  it("5000 行只渲染视口窗口，不一次渲染数千行", async () => {
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd !== "ports_list") return null;
      const limit = (args?.limit as number) ?? 200;
      const offset = (args?.offset as number) ?? 0;
      const rows = Array.from({ length: limit }, (_, i) => mkRow(offset + i + 1, offset + i + 1));
      return { rows, total: 5000, offset, limit } satisfies PortPage;
    });
    const { container } = renderBench();
    await waitFor(() =>
      expect(container.querySelectorAll("tr[data-row]").length).toBeGreaterThan(0),
    );
    const rendered = container.querySelectorAll("tr[data-row]").length;
    expect(rendered).toBeLessThan(50);
    // 占位行把未渲染区域撑出来：滚动条长度与真实行数一致
    const spacers = container.querySelectorAll(".zap-ports-vspace td");
    expect(spacers.length).toBeGreaterThan(0);
    const bottom = spacers[spacers.length - 1] as HTMLElement;
    expect(parseFloat(bottom.style.height || "0")).toBeGreaterThan(0);
  });
});
