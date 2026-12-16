/**
 * 前端搜索链路计时（#21）：invoke 发出 → 回执 → 结果 DOM commit。
 * dev-only 输出到控制台，与后端 `perf\tsearch` 行按时间对齐；不上送、不新增
 * IPC 命令——日志隐私口径见 docs/diagnostics.md（不记录 query 原文）。
 */
export type SearchTiming = {
  /** query 字符数（码点），不记原文 */
  qlen: number;
  /** invoke 发出时刻（performance.now） */
  t0: number;
  /** 回执到达时刻 */
  t1: number;
  /** 结果 DOM commit 时刻 */
  t2: number;
};

/** 一行三段耗时，字段固定便于对照：invoke / commit / total */
export function formatSearchPerf(t: SearchTiming): string {
  const span = (a: number, b: number) => (b - a).toFixed(1);
  return (
    `[zap] search perf qlen=${t.qlen}` +
    ` invoke=${span(t.t0, t.t1)}ms` +
    ` commit=${span(t.t1, t.t2)}ms` +
    ` total=${span(t.t0, t.t2)}ms`
  );
}
