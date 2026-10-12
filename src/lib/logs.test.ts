import { describe, expect, it } from "vitest";
import type { LogLine } from "./api";
import { appendLog, mergeLogs } from "./logs";

const line = (seq: number): LogLine => ({ seq, name: "echo", ts: seq, line: `l${seq}`, source: "app" });

describe("mergeLogs", () => {
  it("keeps lines that arrived while fetching, once", () => {
    const fetched = [line(1), line(2), line(3)];
    const arrived = [line(3), line(4)];
    expect(mergeLogs(fetched, arrived, 10).map((l) => l.seq)).toEqual([1, 2, 3, 4]);
  });

  it("works with an empty buffer and caps the result", () => {
    expect(mergeLogs([], [line(7), line(8)], 10).map((l) => l.seq)).toEqual([7, 8]);
    expect(mergeLogs([line(1), line(2)], [line(3)], 2).map((l) => l.seq)).toEqual([2, 3]);
  });
});

describe("appendLog", () => {
  it("skips an event that arrives after the fetch already included it", () => {
    // Line 3 was in the fetched buffer, but its event is delivered after
    // the merge.
    const buf = mergeLogs([line(1), line(2), line(3)], [], 10);
    appendLog(buf, line(3), 10);
    appendLog(buf, line(2), 10);
    appendLog(buf, line(4), 10);
    const seqs = buf.map((l) => l.seq);
    expect(seqs).toEqual([1, 2, 3, 4]);
    expect(new Set(seqs).size).toBe(seqs.length);
  });

  it("accepts seq 0 into an empty buffer and caps in place", () => {
    const buf: LogLine[] = [];
    appendLog(buf, line(0), 2);
    appendLog(buf, line(1), 2);
    appendLog(buf, line(2), 2);
    expect(buf.map((l) => l.seq)).toEqual([1, 2]);
  });
});
