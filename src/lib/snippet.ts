// A pasted JSON setup (`{"mcpServers": {name: {command, args, env}}}`,
// `servers`, one entry, or the inner object) → its servers that run a
// program. Shared by the package and the program form.

import type { EnvRow } from "./command";

type Json = Record<string, unknown>;

export interface SnippetServer {
  /** `null` for the inner object alone. */
  name: string | null;
  server: Json & { command: string };
}

function isObject(v: unknown): v is Json {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

/** In the order they're listed; empty when none runs a program. */
export function snippetServers(v: unknown): SnippetServer[] {
  const runs = (x: unknown): x is SnippetServer["server"] => isObject(x) && typeof x.command === "string";
  if (runs(v)) return [{ name: null, server: v }];
  if (!isObject(v)) return [];
  for (const m of [v.mcpServers, v.servers, v]) {
    if (!isObject(m)) continue;
    const found = Object.entries(m).flatMap(([name, server]) => (runs(server) ? [{ name, server }] : []));
    if (found.length > 0) return found;
  }
  return [];
}

/**
 * A JSON scalar as a shell would pass it; `null` for anything else.
 * Numbers as `String(n)` (`3000.0` → `3000`); Rust's `number` matches it.
 */
function scalar(v: unknown): string | null {
  return typeof v === "string" || typeof v === "number" || typeof v === "boolean" ? String(v) : null;
}

/** `null` when they aren't a list of plain values. */
export function snippetArgs({ server }: SnippetServer): string[] | null {
  const raw = server.args ?? [];
  if (!Array.isArray(raw)) return null;
  const out = raw.map(scalar);
  return out.every((a) => a !== null) ? out : null;
}

/** `null` when they aren't plain values; a JSON `null` is an empty one. */
export function snippetEnv({ server }: SnippetServer): Record<string, string> | null {
  const raw = server.env ?? {};
  if (!isObject(raw)) return null;
  const out: Record<string, string> = {};
  for (const [k, x] of Object.entries(raw)) {
    const v = x === null ? "" : scalar(x);
    if (v === null) return null;
    out[k] = v;
  }
  return out;
}

/** Settings rows, without values that are placeholders like <YOUR_TOKEN>. */
export function snippetRows(env: Record<string, string>): EnvRow[] {
  return Object.entries(env).map(([name, value]) => ({
    name,
    value: /^<.*>$|^your[-_ ]/i.test(value) ? "" : value,
  }));
}
