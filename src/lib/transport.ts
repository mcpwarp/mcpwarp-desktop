// The "Direct / Web server" fields under More options (docs/PHASE3.md §10):
// what was typed → the `Transport` Rust takes, and back. Mirrors
// `checked_transport` in src-tauri and `valid_http_path` in mcpwarp-core.

import type { Transport } from "./api";

export type Mode = Transport["mode"];

/** The fields as typed: an empty port or path means "mcpwarp finds it". */
export interface TransportFields {
  mode: Mode;
  port: string;
  path: string;
}

export function fieldsOf(t: Transport | undefined): TransportFields {
  if (!t || t.mode === "stdio") return { mode: "stdio", port: "", path: "" };
  return { mode: "http", port: t.port !== undefined ? String(t.port) : "", path: t.path ?? "" };
}

/** `null` when the port field is usable (empty is fine), else what to fix. */
export function portProblem(text: string): string | null {
  const s = text.trim();
  if (!s) return null;
  if (!/^\d{1,5}$/.test(s) || Number(s) < 1 || Number(s) > 65535) return "Use a port number from 1 to 65535.";
  return null;
}

/** `null` when the path field is usable (empty is fine), else what to fix. */
export function pathProblem(text: string): string | null {
  const s = text.trim();
  if (!s) return null;
  if (!s.startsWith("/") || s.length > 512 || !/^[\x21-\x7e]+$/.test(s) || s.includes("#")) {
    return "Start the path with / and leave out spaces, like /mcp.";
  }
  return null;
}

export function fieldsProblem(f: TransportFields): string | null {
  return f.mode === "http" ? (portProblem(f.port) ?? pathProblem(f.path)) : null;
}

/** What Rust takes; only call it on fields without a problem. */
export function toTransport(f: TransportFields): Transport {
  if (f.mode === "stdio") return { mode: "stdio" };
  const t: Transport = { mode: "http" };
  if (f.port.trim()) t.port = Number(f.port.trim());
  if (f.path.trim()) t.path = f.path.trim();
  return t;
}

export function sameTransport(a: Transport | undefined, b: Transport | undefined): boolean {
  return JSON.stringify(toTransport(fieldsOf(a))) === JSON.stringify(toTransport(fieldsOf(b)));
}
