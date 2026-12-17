/// 端口工作台分页口径（#26-B）：纯函数锁语义——页数、请求参数、虚拟窗口
import { describe, expect, it } from "vitest";
import { PORT_ROW_H, pageCountOf, pageRequest, visibleWindow } from "../paging";

describe("端口工作台分页口径（#26-B）", () => {
  it("页数按总数与页大小向上取整，空列表也是 1 页", () => {
    expect(pageCountOf(0, 200)).toBe(1);
    expect(pageCountOf(200, 200)).toBe(1);
    expect(pageCountOf(201, 200)).toBe(2);
    expect(pageCountOf(5000, 200)).toBe(25);
    expect(pageCountOf(10, 0)).toBe(1);
  });

  it("页号 → limit/offset：负页号归零", () => {
    expect(pageRequest(0, 200)).toEqual({ limit: 200, offset: 0 });
    expect(pageRequest(2, 200)).toEqual({ limit: 200, offset: 400 });
    expect(pageRequest(-3, 200)).toEqual({ limit: 200, offset: 0 });
  });

  it("虚拟窗口：只覆盖视口 + 上下文，不渲染整页", () => {
    const w = visibleWindow(0, 270, PORT_ROW_H, 5000);
    expect(w.start).toBe(0);
    // 视口 10 行 + 上下各 6 行上下文
    expect(w.end).toBeLessThan(30);
    expect(w.end).toBeGreaterThan(10);
    expect(w.topPad).toBe(0);
    // 占位高度把未渲染区域撑出来（滚动条长度与真实行数一致）
    expect(w.bottomPad).toBe((5000 - w.end) * PORT_ROW_H);
  });

  it("虚拟窗口：滚到中段时上下占位都成立", () => {
    const mid = visibleWindow(PORT_ROW_H * 100, 270, PORT_ROW_H, 5000);
    expect(mid.start).toBeGreaterThan(90);
    expect(mid.topPad).toBe(mid.start * PORT_ROW_H);
    expect(mid.end).toBeLessThan(5000);
    expect(mid.end).toBeGreaterThan(mid.start);
  });

  it("虚拟窗口：空列表与非法行高不炸", () => {
    expect(visibleWindow(0, 270, PORT_ROW_H, 0)).toEqual({
      start: 0,
      end: 0,
      topPad: 0,
      bottomPad: 0,
    });
    expect(visibleWindow(0, 270, 0, 100).end).toBe(0);
  });
});
