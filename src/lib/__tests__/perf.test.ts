import { describe, expect, it } from "vitest";
import { formatSearchPerf } from "../perf";

describe("formatSearchPerf（搜索链路计时）", () => {
  it("三段耗时按 invoke/commit/total 输出并保留一位小数", () => {
    const line = formatSearchPerf({
      qlen: 3,
      t0: 1000,
      t1: 1012.34,
      t2: 1018.96,
    });
    expect(line).toBe(
      "[zap] search perf qlen=3 invoke=12.3ms commit=6.6ms total=19.0ms"
    );
  });

  it("不携带 query 原文——只有长度", () => {
    const line = formatSearchPerf({ qlen: 12, t0: 0, t1: 5, t2: 8 });
    expect(line).not.toContain("password");
    expect(line).toContain("qlen=12");
  });
});
