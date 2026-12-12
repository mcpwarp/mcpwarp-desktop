import type { LogLine } from "./api";

/**
 * A fetched buffer plus the lines that arrived as events while it was being
 * fetched, without duplicates, in `seq` order, keeping the newest `cap`.
 */
export function mergeLogs(fetched: LogLine[], arrived: LogLine[], cap: number): LogLine[] {
  const last = fetched.length ? fetched[fetched.length - 1].seq : 0;
  const merged = fetched.concat(arrived.filter((l) => l.seq > last));
  return merged.length > cap ? merged.slice(merged.length - cap) : merged;
}

/**
 * Appends a line that arrived as an event, in place, keeping the newest
 * `cap`. A line the buffer already has (the fetch included it before its
 * event was delivered) is skipped, so `seq` stays unique.
 */
export function appendLog(buf: LogLine[], l: LogLine, cap: number): void {
  if (l.seq <= (buf.at(-1)?.seq ?? -1)) return;
  buf.push(l);
  if (buf.length > cap) buf.splice(0, buf.length - cap);
}
