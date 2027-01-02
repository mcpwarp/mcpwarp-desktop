// The "Program on this computer" form: what was typed, chosen or pasted →
// what `server_add` takes, a suggested name, and the env name rule. Mirrors
// `valid_env_name` in mcpwarp-core.

import { slugify } from "./normalize";
import { snippetArgs, snippetEnv, snippetRows, snippetServers, type SnippetServer } from "./snippet";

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

/** One word as typed in the Command field: `splitArgs` gives back just `word`. */
export function quoteWord(word: string): string {
  if (word && !/[\s"']/.test(word)) return word;
  return word
    .split('"')
    .map((part) => `"${part}"`)
    .join(`'"'`);
}

/** The folder of a chosen batch file, which may count on starting there; `null` for any other program. */
export function batchFolder(path: string): string | null {
  return /^(.+[\\/])[^\\/]+\.(bat|cmd)$/i.exec(path)?.[1] ?? null;
}

/**
 * What to fix while a value is still to be filled in: an argument that is a
 * `<placeholder>`, alone or after `--name=`, or VS Code's `${input:…}`.
 */
export function placeholderProblem(args: string[], env: Record<string, string>): string | null {
  const arg = args.find((a) => /^([^=]*=)?<[^<>]+>$|\$\{input:/.test(a));
  if (arg !== undefined) return `Replace “${arg}” with your own value.`;
  for (const [name, value] of Object.entries(env)) {
    const input = /\$\{input:[^}]*\}?/.exec(value);
    if (input) return `Replace “${input[0]}” in ${name} with your own value.`;
  }
  return null;
}

/** What a pasted setup's server fills in. */
export interface ProgramFill {
  command: string;
  argsText: string;
  rows: EnvRow[];
  cwd: string;
  /** The server's name in the setup. */
  name: string | null;
}

const UNREADABLE = "mcpwarp couldn't read that setup. Copy the whole block, from the first { to the last }.";

function looksLikeJson(text: string): boolean {
  const s = text.replace(/^(?:\s|\/\/[^\n]*\n|\/\*[\s\S]*?\*\/)+/, "");
  return /^(?:[{}[\]]|["'“”][^"'“”]*["'“”]\s*:|[\w.-]+\s*:\s*[{["'“])/.test(s);
}

/** The JSON in a Markdown fence (```json title="…") wherever it is, else the whole text. */
function setupText(text: string): string {
  const blocks = text.matchAll(/```(?:(?:[^\n`{][^\n`]*)?\n|\w*)([\s\S]*?)(?:```|$)/g);
  return [...blocks].map((m) => m[1]).find(looksLikeJson) ?? text;
}

/** Whether it's (part of) a JSON setup, readable or not, and no command. */
export function isSetup(text: string): boolean {
  return looksLikeJson(setupText(text));
}

/** JSON, also with comments and trailing commas; strings match first, so they stay as they are. */
function parseJson(text: string): unknown {
  const loose = text
    .replace(/("(?:\\.|[^"\\])*")|\/\/[^\r\n]*|\/\*[\s\S]*?\*\//g, (_, string?: string) => string ?? " ")
    .replace(/("(?:\\.|[^"\\])*")|,(?=\s*[}\]])/g, (_, string?: string) => string ?? "");
  for (const s of [text, loose]) {
    try {
      return JSON.parse(s);
    } catch {
      // The next one, if any.
    }
  }
  return undefined;
}

/** The servers in a pasted setup, or what's wrong with it. */
export function readSetup(text: string): { servers: SnippetServer[] } | { error: string } {
  const s = setupText(text);
  // Docs often show only `"name": {…}`, to go inside an existing file.
  const v = parseJson(s) ?? parseJson(`{${s}\n}`);
  if (v === undefined) return { error: UNREADABLE };
  let servers = snippetServers(v);
  // VS Code's settings.json: {"mcp": {"servers": {…}}}.
  if (servers.length === 0) servers = snippetServers((v as { mcp?: unknown }).mcp);
  if (servers.length > 0) return { servers };
  return { error: "That setup doesn't start a program. If it has a web address, this option can't use it." };
}

export function programFill(s: SnippetServer): ProgramFill | { error: string } {
  const args = snippetArgs(s);
  const env = snippetEnv(s);
  if (!args || !env) return { error: UNREADABLE };
  // The field holds one per line, trimmed: anything else would change unseen.
  if (args.some((a) => a === "" || a !== a.trim() || /[\r\n]/.test(a))) {
    return {
      error:
        "One of the arguments in that setup is empty, has line breaks, or starts or ends with a space. mcpwarp can't use that yet.",
    };
  }
  return {
    command: quoteWord(s.server.command),
    argsText: args.join("\n"),
    rows: snippetRows(env),
    cwd: typeof s.server.cwd === "string" ? s.server.cwd : "",
    name: s.name,
  };
}

/** For the confirmation: characters that are invisible or turn the text around, as codes. */
export function visible(text: string): string {
  // U+2800 is a blank Braille cell: a symbol, but it looks like a space.
  return text.replace(/[\p{C}\p{Z}\p{DI}\u2800]/gu, (c) =>
    c === " " ? c : `[U+${c.codePointAt(0)!.toString(16).toUpperCase().padStart(4, "0")}]`,
  );
}

/**
 * Settings that can make a program load or run something else, or get its
 * packages elsewhere. The confirmation shows their values.
 */
export function changesWhatRuns(name: string): boolean {
  return /^(PATH|PATHEXT|COMSPEC|BASH_ENV|NODE_OPTIONS|NODE_PATH|PYTHON(PATH|HOME|STARTUP)|PERL5(OPT|LIB)|RUBY(OPT|LIB)|(JAVA_TOOL|JDK_JAVA|_JAVA)_OPTIONS|LD_(PRELOAD|LIBRARY_PATH|AUDIT)|DYLD_.*|npm_config_registry|UV_(INDEX|INDEX_URL|DEFAULT_INDEX|EXTRA_INDEX_URL)|PIP_(INDEX_URL|EXTRA_INDEX_URL))$/i.test(
    name,
  );
}

/** `user:password@` in URLs as `••••@`. Never past a slash: what follows the @ must be the real host. */
export function maskLogins(value: string): string {
  return value.replace(/:\/\/[^\s/\\?#]*@/g, "://••••@");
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
 * `server` when that leaves nothing a name can have (服务器).
 */
export function suggestCommandName(command: string, args: string[]): string {
  const base = (s: string) => s.split(/[\\/]/).pop() ?? s;
  const words = [command, ...args].map(base);
  const pick = words.find((w) => w && !w.startsWith("-") && !RUNNERS.has(w)) ?? base(command);
  const cleaned = pick
    .replace(/^@[^/]+\//, "")
    .replace(/@[^@]*$/, "")
    .replace(/\.(js|mjs|cjs|py|exe|bat|cmd)$/i, "")
    .replace(/^(mcp-server-|server-)/, "")
    .replace(/(-mcp-server|-mcp)$/, "");
  return slugify(cleaned) || (command ? "server" : "");
}
