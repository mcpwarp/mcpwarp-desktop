// The developer-only "Custom command" form: what was typed → what
// `server_add` takes, a suggested name, and the env name rule. Mirrors
// `valid_env_name` in mcpwarp-core.

import { slugify } from "./normalize";

export interface EnvRow {
  name: string;
  value: string;
}

/** Splits a command line on spaces, keeping "quoted parts" together. */
export function splitArgs(line: string): string[] {
  const out: string[] = [];
  let cur = "";
  let quote: string | null = null;
  let has = false;
  for (const ch of line) {
    if (quote) {
      if (ch === quote) quote = null;
      else cur += ch;
    } else if (ch === '"' || ch === "'") {
      quote = ch;
      has = true;
    } else if (/\s/.test(ch)) {
      if (has || cur) out.push(cur);
      cur = "";
      has = false;
    } else {
      cur += ch;
    }
  }
  if (has || cur) out.push(cur);
  return out;
}

/**
 * The program and its arguments. A whole command line typed into the
 * Command field is split; the Arguments box is one argument per line.
 */
export function commandParts(command: string, argsText: string): { command: string; args: string[] } {
  const words = splitArgs(command.trim());
  const extra = argsText
    .split("\n")
    .map((a) => a.trim())
    .filter((a) => a.length > 0);
  return { command: words[0] ?? "", args: [...words.slice(1), ...extra] };
}

export function validEnvName(name: string): boolean {
  return /^[A-Za-z_][A-Za-z0-9_]*$/.test(name);
}

/** `null` when the rows are usable, else what to fix. Blank rows are ignored. */
export function envProblem(rows: EnvRow[]): string | null {
  const seen = new Set<string>();
  for (const r of rows) {
    const name = r.name.trim();
    if (!name && !r.value) continue;
    if (!name) return "Every setting needs a name.";
    if (!validEnvName(name)) return `“${name}” can't be a setting name. Use letters, numbers and _.`;
    if (seen.has(name)) return `“${name}” is listed twice.`;
    seen.add(name);
  }
  return null;
}

export function envMap(rows: EnvRow[]): Record<string, string> {
  const out: Record<string, string> = {};
  for (const r of rows) {
    const name = r.name.trim();
    if (name) out[name] = r.value;
  }
  return out;
}

const RUNNERS = new Set(["npx", "uvx", "pnpm", "bunx", "pipx", "uv", "npm", "dlx", "run", "exec", "tool"]);

/**
 * A name from the command: the package for `npx -y @scope/server-x`, else
 * the program's file name. Common prefixes and suffixes are dropped.
 */
export function suggestCommandName(command: string, args: string[]): string {
  const base = (s: string) => s.split(/[\\/]/).pop() ?? s;
  const words = [command, ...args].map(base);
  const pick = words.find((w) => w && !w.startsWith("-") && !RUNNERS.has(w)) ?? base(command);
  const cleaned = pick
    .replace(/^@[^/]+\//, "")
    .replace(/@[^@]*$/, "")
    .replace(/\.(js|mjs|cjs|py|exe)$/i, "")
    .replace(/^(mcp-server-|server-)/, "")
    .replace(/(-mcp-server|-mcp)$/, "");
  return slugify(cleaned);
}
