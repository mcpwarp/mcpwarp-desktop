// Words for the bundled Node.js and uv (`runtimes_status`).

import type { RuntimesStatus } from "./api";

function fix(s: RuntimesStatus): string {
  return s.debug_build ? "run pnpm runtimes" : "reinstall mcpwarp";
}

/** The Settings "Runtimes" line: "Node 24.21.0 · uv 0.12.19", or what's missing and how to fix it. */
export function runtimesLine(s: RuntimesStatus | null): string {
  if (!s) return "…";
  if (!s.node.present && !s.uv.present) return `not bundled: ${fix(s)}`;
  const node = s.node.present ? `Node ${s.node.version}` : "Node missing";
  const uv = s.uv.present ? `uv ${s.uv.version}` : "uv missing";
  const line = `${node} · ${uv}`;
  return s.node.present && s.uv.present ? line : `${line} (${fix(s)})`;
}

function list(names: string[]): string {
  return names.length < 2 ? names.join("") : `${names.slice(0, -1).join(", ")} and ${names.at(-1)}`;
}

/**
 * The Custom command hint, accurate per runtime: names whose runtime is
 * bundled run it; everything else is looked up in the system folders, and
 * also on the app's PATH while a runtime is missing.
 */
export function commandHint(s: RuntimesStatus | null): string {
  const builtIn = [
    ...(s?.node.present ? ["node", "npm", "npx"] : []),
    ...(s?.uv.present ? ["uv", "uvx", "python"] : []),
  ];
  const where = "the system folders (and Homebrew's on a Mac)";
  if (builtIn.length === 0) return `A program name is looked up in ${where}, then your PATH.`;
  const rest = s?.node.present && s?.uv.present ? "not your shell's PATH" : "then your PATH";
  return `${list(builtIn)} use mcpwarp's built-in copies; other program names are looked up in ${where}, ${rest}.`;
}
