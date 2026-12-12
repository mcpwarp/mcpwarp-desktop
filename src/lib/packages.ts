// The "From a package" form: what was typed or pasted → registry, package,
// version, arguments; a suggested name; words for the test panel. The
// parser mirrors mcpwarp-core's `processes::packages::input`; both run
// tests/fixtures/package-input.json.

import type { PackageLookup, PackageTestResult, ProgressPhase, Registry, Target } from "./api";
import { splitArgs, type EnvRow } from "./command";
import { slugify } from "./normalize";

export interface Parsed {
  /** `null` when the input doesn't say (a bare name): the toggle decides. */
  registry: Registry | null;
  package: string;
  /** Only an exact version; a tag or a range means "resolve it". */
  version: string | null;
  /** The program to run, when the snippet names one (`uvx --from pkg cmd`). */
  command: string | null;
  args: string[];
  env: Record<string, string>;
  /** The server's name in a JSON snippet. */
  name: string | null;
}

export type ParseErrorKind = "empty" | "docker" | "command" | "github" | "unsupported" | "unrecognized";

export type ParseResult = { ok: true; value: Parsed } | { ok: false; kind: ParseErrorKind; message: string };

const MESSAGES: Record<ParseErrorKind, string> = {
  empty: "Paste a package name or the setup from its instructions.",
  docker: "Docker servers aren't supported yet.",
  command: "That's a command, not a package.",
  github: "That looks like a GitHub repository. Paste the setup command from its README, or the package name from npm or PyPI.",
  unsupported: "Custom registries and extra packages aren't supported.",
  unrecognized: "mcpwarp couldn't find a package name in that.",
};

const EXTRAS = "Packages with extras, like pkg[cli], aren't supported yet.";

class ParseError extends Error {
  constructor(
    readonly kind: ParseErrorKind,
    message?: string,
  ) {
    super(message ?? MESSAGES[kind]);
  }
}

/**
 * Mirrors `exact_version`: no tag, range or spaces. npm: full semver,
 * `MAJOR.MINOR.PATCH[-pre][+build]`; PyPI: starting with a digit.
 */
export function exactVersion(registry: Registry, v: string): boolean {
  if (v.length === 0 || v.length > 64) return false;
  if (registry === "npm") return /^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$/.test(v);
  return /^[0-9][A-Za-z0-9.\-+_!]*$/.test(v);
}

/** Mirrors `valid_package_name`. */
export function validPackageName(registry: Registry, name: string): boolean {
  if (registry === "pypi") return /^[A-Za-z0-9]([A-Za-z0-9._-]*[A-Za-z0-9])?$/.test(name);
  const m = /^(?:@([A-Za-z0-9\-._~]+)\/)?([A-Za-z0-9\-._~]+)$/.exec(name);
  return m !== null && name.length <= 214 && !/^[._-]/.test(m[2]) && !(m[1] ?? "").startsWith("-");
}

/** PEP 503: lowercase, runs of `-_.` as one `-`. */
export function normalizePypi(name: string): string {
  return name
    .toLowerCase()
    .replace(/[-_.]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

export function parseInput(input: string): ParseResult {
  try {
    return { ok: true, value: parse(input) };
  } catch (e) {
    if (e instanceof ParseError) return { ok: false, kind: e.kind, message: e.message };
    throw e;
  }
}

function parse(input: string): Parsed {
  let s = input.trim();
  if (s.startsWith("$ ")) s = s.slice(2).trim();
  if (!s) throw new ParseError("empty");
  if (s.startsWith("{")) return parseJson(s);
  return parseTokens(splitArgs(s.replace(/\\\r?\n/g, " ")));
}

type Json = Record<string, unknown>;

function isObject(v: unknown): v is Json {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

/**
 * A JSON scalar as a shell would pass it; `null` only where `nullOk`.
 * Numbers as `String(n)` (`3000.0` → `3000`); Rust's `number` matches it.
 */
function scalar(v: unknown, nullOk: boolean): string {
  if (typeof v === "string") return v;
  if (typeof v === "number" || typeof v === "boolean") return String(v);
  if (v === null && nullOk) return "";
  throw new ParseError("unrecognized");
}

function parseJson(s: string): Parsed {
  let v: unknown;
  try {
    v = JSON.parse(s);
  } catch {
    throw new ParseError("unrecognized");
  }
  const hasCommand = (x: unknown): x is Json => isObject(x) && typeof x.command === "string";
  // Several servers: the first by name, like the Rust side.
  const firstEntry = (m: unknown): [string | null, Json] | null => {
    if (!isObject(m)) return null;
    const found = Object.entries(m)
      .filter((e): e is [string, Json] => hasCommand(e[1]))
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
    return found[0] ?? null;
  };
  let entry: [string | null, Json] | null = null;
  if (hasCommand(v)) entry = [null, v];
  else if (isObject(v)) entry = firstEntry(v.mcpServers) ?? firstEntry(v.servers) ?? firstEntry(v);
  if (!entry) throw new ParseError("unrecognized");
  const [name, server] = entry;
  const tokens = [server.command as string];
  if (Array.isArray(server.args)) for (const a of server.args) tokens.push(scalar(a, false));
  else if (server.args !== undefined && server.args !== null) throw new ParseError("unrecognized");
  const p = parseTokens(tokens);
  p.name = name;
  if (isObject(server.env)) {
    for (const [k, x] of Object.entries(server.env)) p.env[k] = scalar(x, true);
  } else if (server.env !== undefined && server.env !== null) throw new ParseError("unrecognized");
  return p;
}

function program(t: string): string {
  const base = (t.split(/[/\\]/).pop() ?? t).toLowerCase();
  return base.replace(/\.(exe|cmd)$/, "");
}

const COMMANDS = new Set(["node", "deno", "bun", "sh", "bash", "zsh", "cmd", "powershell", "java", "go"]);

const SEGMENT = /^[A-Za-z0-9_.-]+$/;
const SCRIPT = /\.(js|mjs|cjs|ts|py|sh|exe|bat|cmd)$/i;
/** `bin/run`, `dist/server`: a path into a project, not `owner/repo`. */
const DIRS = new Set(["bin", "build", "dist", "lib", "node_modules", "out", "scripts", "src", "target", "venv"]);

/** Mirrors `github_url`: `https://github.com/o/r…`, `github.com/o/r.git`. */
function githubUrl(t: string): boolean {
  const m = /^(?:https?:\/\/)?(?:www\.)?github\.com\/([^/?#]+)\/([^/?#]+)(?:[/?#]|$)/i.exec(t);
  return m !== null && SEGMENT.test(m[1]) && SEGMENT.test(m[2]);
}

/** Mirrors `github_shorthand`: `owner/repo`, not `dir.d/x`, `a/b.py` or `bin/run`. */
function githubShorthand(t: string): boolean {
  const parts = t.split("/");
  if (parts.length !== 2) return false;
  const [owner, repo] = parts;
  return (
    SEGMENT.test(owner) &&
    SEGMENT.test(repo) &&
    !owner.includes(".") &&
    !DIRS.has(owner.toLowerCase()) &&
    !SCRIPT.test(repo)
  );
}

function parseTokens(t: string[]): Parsed {
  const first = t[0];
  if (first === undefined) throw new ParseError("empty");
  if (first.startsWith("@")) return bare(first, t.slice(1));
  if (githubUrl(first)) throw new ParseError("github");
  const prog = program(first);
  const rest = t.slice(1);
  const sub = rest[0];
  switch (prog) {
    case "cmd":
      // Windows snippets: `cmd /c npx -y …`.
      if (sub !== undefined && (sub.toLowerCase() === "/c" || sub.toLowerCase() === "/k")) {
        return parseTokens(rest.slice(1));
      }
      break;
    case "npx":
    case "bunx":
      return runner("npm", rest);
    case "npm":
    case "pnpm":
    case "yarn":
      if (sub === "exec" || sub === "x" || sub === "dlx") return runner("npm", rest.slice(1));
      if (sub === "install" || sub === "i" || sub === "add" || sub === "isntall") return install("npm", rest.slice(1));
      throw new ParseError("unrecognized");
    case "uvx":
      return runner("pypi", rest);
    case "uv":
      if (sub === "tool" && rest[1] === "run") return runner("pypi", rest.slice(2));
      if ((sub === "tool" || sub === "pip") && rest[1] === "install") return install("pypi", rest.slice(2));
      throw new ParseError("unrecognized");
    case "pipx":
      if (sub === "run") return runner("pypi", rest.slice(1));
      if (sub === "install") return install("pypi", rest.slice(1));
      throw new ParseError("unrecognized");
    case "pip":
    case "pip3":
      if (sub === "install") return install("pypi", rest.slice(1));
      throw new ParseError("unrecognized");
    case "python":
    case "python3":
    case "py":
      if (rest[0] === "-m" && (rest[1] === "pip" || rest[1] === "pip3") && rest[2] === "install") {
        return install("pypi", rest.slice(3));
      }
      throw new ParseError("command");
    case "docker":
    case "podman":
      throw new ParseError("docker");
  }
  if (!COMMANDS.has(prog) && githubShorthand(first)) throw new ParseError("github");
  if (COMMANDS.has(prog) || /[/\\]/.test(first) || /^[.~]/.test(first)) throw new ParseError("command");
  return bare(first, rest);
}

const REFUSED = new Set([
  "--index-url",
  "--extra-index-url",
  "--default-index",
  "--index",
  "--registry",
  "--with",
  "--with-editable",
  "--with-requirements",
  "--python",
  "-i",
]);

/** Flags mcpwarp can't honour; `-p`/`-w` are `--python`/`--with` only to the Python tools. */
function refused(registry: Registry, flag: string): boolean {
  return REFUSED.has(flag) || (registry === "pypi" && (flag === "-p" || flag === "-w"));
}

function namesPackage(registry: Registry, flag: string): boolean {
  return flag === "--from" || flag === "--package" || flag === "--spec" || (registry === "npm" && flag === "-p");
}

const INSTALL_VALUE_FLAGS = new Set([
  "-r",
  "--requirement",
  "-c",
  "--constraint",
  "-e",
  "--editable",
  "--prefix",
  "-t",
  "--target",
  "--cache-dir",
  "--tag",
  "-w",
  "--workspace",
]);

function splitFlag(tok: string): [string, string | null] {
  const eq = tok.indexOf("=");
  return eq >= 0 ? [tok.slice(0, eq), tok.slice(eq + 1)] : [tok, null];
}

function runner(registry: Registry, rest: string[]): Parsed {
  let from: string | null = null;
  let i = 0;
  while (i < rest.length) {
    const tok = rest[i];
    if (tok === "--") {
      i++;
      break;
    }
    if (!tok.startsWith("-")) break;
    const [flag, inline] = splitFlag(tok);
    if (refused(registry, flag)) throw new ParseError("unsupported");
    if (namesPackage(registry, flag)) {
      let value: string;
      if (inline !== null) value = inline;
      else {
        i++;
        value = rest[i] ?? "";
      }
      from = value;
    }
    i++;
  }
  const positional = rest[i];
  let spec: string;
  let command: string | null = null;
  if (from !== null) {
    spec = from;
    command = positional ?? null;
  } else {
    if (positional === undefined) throw new ParseError("unrecognized");
    spec = positional;
  }
  let args = rest.slice(i + 1);
  if (args[0] === "--") args = args.slice(1);
  const [name, version] = splitSpec(registry, spec);
  const pkg = checked(registry, name);
  if (command !== null && !commandDiffers(registry, pkg, command)) command = null;
  return { registry, package: pkg, version, command, args, env: {}, name: null };
}

function commandDiffers(registry: Registry, pkg: string, command: string): boolean {
  return registry === "npm" ? pkg.split("/").pop() !== command : normalizePypi(pkg) !== normalizePypi(command);
}

function install(registry: Registry, rest: string[]): Parsed {
  let spec: string | undefined;
  for (let i = 0; i < rest.length; i++) {
    const tok = rest[i];
    if (tok.startsWith("-")) {
      const [flag, inline] = splitFlag(tok);
      if (refused(registry, flag)) throw new ParseError("unsupported");
      if (inline === null && INSTALL_VALUE_FLAGS.has(flag)) i++;
    } else {
      spec = tok;
      break;
    }
  }
  if (spec === undefined) throw new ParseError("unrecognized");
  const [name, version] = splitSpec(registry, spec);
  return { registry, package: checked(registry, name), version, command: null, args: [], env: {}, name: null };
}

function bare(first: string, rest: string[]): Parsed {
  if (rest.length > 0) throw new ParseError("unrecognized");
  const registry: Registry | null = first.startsWith("@")
    ? "npm"
    : first.includes("==") || first.includes("[")
      ? "pypi"
      : null;
  const [name, version] = splitSpec(registry ?? "npm", first);
  return { registry, package: checked(registry, name), version, command: null, args: [], env: {}, name: null };
}

function checked(registry: Registry | null, name: string): string {
  const ok = registry ? validPackageName(registry, name) : validPackageName("npm", name) || validPackageName("pypi", name);
  if (!ok) throw new ParseError("unrecognized");
  return name;
}

function splitSpec(registry: Registry, spec: string): [string, string | null] {
  const exact = (v: string) => (exactVersion(registry, v) ? v : null);
  if (registry === "pypi") {
    const m = /[[=<>~!@; ]/.exec(spec);
    const end = m ? m.index : spec.length;
    const name = spec.slice(0, end);
    const after = spec.slice(end).trimStart();
    if (after.startsWith("[")) throw new ParseError("unsupported", EXTRAS);
    let version: string | null = null;
    if (after.startsWith("==")) version = exact(after.slice(2).trim());
    else if (after.startsWith("@")) version = exact(after.slice(1).trim());
    return [name, version];
  }
  const at = spec.lastIndexOf("@");
  return at > 0 ? [spec.slice(0, at), exact(spec.slice(at + 1))] : [spec, null];
}

/** Whether the input is more than a name: a command line or a snippet. */
export function isSnippet(input: string): boolean {
  const s = input.trim();
  return s.startsWith("{") || /\s/.test(s);
}

/**
 * What a command or snippet fills in below the Package field, which keeps
 * the text. Not the version: [`nextVersion`] follows the text for that.
 */
export interface SnippetFill {
  registry: Registry | null;
  /** The package these are for: another one fills them again. */
  package: string;
  /** The Options field: one per line. */
  args: string;
  /** The Settings rows it names, placeholders emptied. */
  rows: EnvRow[];
  command: string;
  /** The server's name in a JSON snippet. */
  name: string | null;
}

/** `null` for a plain name, or text that doesn't parse. */
export function snippetFill(input: string): SnippetFill | null {
  if (!isSnippet(input)) return null;
  const r = parseInput(input);
  if (!r.ok) return null;
  const p = r.value;
  return {
    registry: p.registry,
    package: p.package,
    args: p.args.join("\n"),
    rows: Object.entries(p.env).map(([name, value]) => ({
      name,
      // Placeholders like <YOUR_TOKEN> aren't values: the form drops them,
      // the parser keeps what was pasted.
      value: /^<.*>$|^your[-_ ]/i.test(value) ? "" : value,
    })),
    command: p.command ?? "",
    name: p.name,
  };
}

/** What a fill changes below the Package field; a field left out stays as it is. */
export interface Refill {
  args?: string;
  rows?: EnvRow[];
  command?: string;
  name?: string | null;
}

/**
 * What the text, read as `next`, fills in below, given `last` filled them
 * and `rows` are the Settings rows now. The first fill, or another
 * package, fills everything; otherwise only what the text now says
 * differently than at the last fill, so an edit or a paste elsewhere in
 * the text keeps what was typed below since.
 */
export function refill(last: SnippetFill | null, next: SnippetFill | null, rows: EnvRow[]): Refill {
  if (next === null) return {};
  if (last === null || last.package !== next.package || last.registry !== next.registry) {
    return { args: next.args, rows: next.rows, command: next.command, name: next.name };
  }
  const out: Refill = {};
  if (next.args !== last.args) out.args = next.args;
  if (JSON.stringify(next.rows) !== JSON.stringify(last.rows)) out.rows = mergeRows(rows, last.rows, next.rows);
  if (next.command !== last.command) out.command = next.command;
  if (next.name !== last.name) out.name = next.name;
  return out;
}

/**
 * The Settings rows once the snippet's settings went from `last` to
 * `next`. Rows the snippet didn't fill stay. A setting it still names
 * keeps the row's value, unless the snippet's own value changed to a real
 * one. A setting it no longer names goes, unless a value of the user's own
 * was typed there. A setting it names anew is added.
 */
export function mergeRows(rows: EnvRow[], last: EnvRow[], next: EnvRow[]): EnvRow[] {
  const was = new Map(last.map((r) => [r.name, r.value]));
  const now = new Map(next.map((r) => [r.name, r.value]));
  const out: EnvRow[] = [];
  for (const r of rows) {
    const name = r.name.trim();
    const before = was.get(name);
    const after = now.get(name);
    if (before === undefined) out.push({ name: r.name, value: r.value });
    else if (after === undefined) {
      if (r.value !== "" && r.value !== before) out.push({ name: r.name, value: r.value });
    } else out.push({ name: r.name, value: after !== before && after !== "" ? after : r.value });
  }
  for (const r of next) {
    if (!was.has(r.name) && !out.some((o) => o.name.trim() === r.name)) out.push({ name: r.name, value: r.value });
  }
  return out;
}

export interface VersionState {
  version: string;
  /** Typed by hand: a lookup or a test doesn't replace it. */
  touched: boolean;
  /** What the field last followed in the input. */
  from: VersionSource | null;
  /** The `registry package` the lookup put its latest in for: not again, so a cleared field stays cleared. */
  latestFor: string | null;
}

/** What the Version field follows: the `registry package`, and the exact version the text names. */
export interface VersionSource {
  key: string;
  pin: string | null;
}

/**
 * The Version field once the input says `now` (`null`: text that doesn't
 * parse, for now, which changes nothing). Another package (or registry)
 * starts it over from the text's version or empty, so one package's
 * version is never pinned on another; a version the text names anew
 * replaces it, typed or not; one taken out of the text leaves it empty for
 * the lookup to fill, unless another was typed there. An edit that changes
 * neither keeps it as it is, typed or cleared.
 */
export function nextVersion(s: VersionState, now: VersionSource | null): VersionState {
  const before = s.from;
  if (now === null || (before?.key === now.key && before.pin === now.pin)) return s;
  if (before === null || before.key !== now.key) {
    return { version: now.pin ?? "", touched: false, from: now, latestFor: null };
  }
  if (now.pin !== null) return { ...s, version: now.pin, touched: false, from: now };
  return s.version.trim() === before.pin
    ? { version: "", touched: false, from: now, latestFor: null }
    : { ...s, from: now };
}

/**
 * The Version field once the lookup for the package it follows answered
 * with `latest` (`null`: a miss). The latest goes in once per package,
 * never over a typed version or one the text names; a miss empties it.
 */
export function versionFromLookup(s: VersionState, latest: string | null): VersionState {
  if (s.from === null || s.touched || s.from.pin !== null || s.latestFor === s.from.key) return s;
  return latest === null ? { ...s, version: "" } : { ...s, version: latest, latestFor: s.from.key };
}

/**
 * The Package field's text once the toggle is set to `to` by hand (`r`:
 * the text parsed): as it is when it agrees or doesn't say; just the
 * package name when a command said the other registry, so the field and
 * the toggle never disagree; `null` when the name itself is the other
 * registry's (a scope, `==`), so `to` can't be picked.
 */
export function textForRegistry(input: string, r: ParseResult | null, to: Registry): string | null {
  if (!r?.ok || r.value.registry === null || r.value.registry === to) return input;
  if (!isSnippet(input)) return null;
  const bare = parseInput(r.value.package);
  return bare.ok && bare.value.registry === null ? r.value.package : null;
}

/**
 * A server name from a package: scope, `mcp-server-` / `server-` prefixes
 * and `-mcp` / `-mcp-server` suffixes dropped.
 */
export function suggestPackageName(pkg: string): string {
  const slug = slugify(pkg.replace(/^@[^/]+\//, ""));
  const cleaned = slug.replace(/^(mcp-server-|server-)/, "").replace(/(-mcp-server|-mcp)$/, "");
  return cleaned || slug;
}

export function registryLabel(r: Registry): string {
  return r === "npm" ? "npm" : "PyPI";
}

/**
 * The lookup's line under the Package field: what the input was read as,
 * never at odds with the Version field (`version`). It names a version
 * only when that's the one a test would install (the latest for an empty
 * field) and the lookup knows it (the one looked up, or the latest), and
 * says "no version X" only while the field still asks for X, the version
 * the text named (`pin`). `null`: nothing to say.
 */
export function lookupLine(l: PackageLookup, version: string, pin: string | null): { ok: boolean; text: string } | null {
  const v = version.trim();
  if (!l.found) return l.reason === "no_version" && v !== pin ? null : { ok: false, text: l.detail };
  const wanted = v === "" || v === "latest" ? l.latest : v;
  const what = wanted === l.version || wanted === l.latest ? `${l.package} ${wanted}` : l.package;
  return {
    ok: true,
    text: `Found: ${what} on ${registryLabel(l.registry)}.${l.description ? ` ${l.description}` : ""}`,
  };
}

/** The row's local label: `npm · server-github 2025.4.8`. */
export function packageLabel(t: Extract<Target, { type: "package" }>): string {
  return `${registryLabel(t.registry)} · ${t.package.replace(/^@[^/]+\//, "")} ${t.version}`;
}

/** A Settings row; `saved` is the name it had when the sheet opened. */
export interface SettingsRow extends EnvRow {
  saved?: string;
}

/**
 * What `server_set_env` should get from a Settings sheet. A saved name
 * left empty keeps its value; one renamed keeps it under the new name
 * (`renames`); one removed is deleted (`null`); a typed value replaces it;
 * a new name is set even when empty.
 */
export function envChanges(
  saved: readonly string[],
  rows: readonly SettingsRow[],
): { env: Record<string, string | null>; renames: Record<string, string> } {
  const env: Record<string, string | null> = {};
  const renames: Record<string, string> = {};
  const present = new Set<string>();
  for (const r of rows) {
    const name = r.name.trim();
    if (!name) continue;
    present.add(name);
    const from = r.saved !== undefined && saved.includes(r.saved) ? r.saved : null;
    if (from !== null && from !== name) {
      if (r.value !== "") env[name] = r.value;
      else renames[from] = name;
    } else if (!saved.includes(name) || r.value !== "") env[name] = r.value;
  }
  const moved = new Set(Object.keys(renames));
  for (const name of saved) if (!present.has(name) && !moved.has(name)) env[name] = null;
  return { env, renames };
}

/** The test panel's steps, in order. */
export const STEPS: { label: string; phases: ProgressPhase[] }[] = [
  { label: "Finding the package", phases: ["resolving"] },
  { label: "Downloading and installing", phases: ["downloading", "installing"] },
  { label: "Starting it", phases: ["starting"] },
  { label: "Saying hello", phases: ["hello", "listing"] },
];

/** Where `phase` is in [`STEPS`]; -1 before the first. */
export function stepOf(phase: ProgressPhase | null): number {
  if (phase === null) return -1;
  return STEPS.findIndex((s) => s.phases.includes(phase));
}

export type StepState = "done" | "active" | "failed" | "pending";

/**
 * How step `i` of the panel looks. Steps past [`STEPS`] are "Add server"'s
 * own "Adding it". `at` is where the test got to (`stepOf`); `ok` whether
 * its result passed (`null`: no result yet). Adding after a failed test
 * ("Add anyway") leaves the failed steps as they were.
 */
export function stepState(
  i: number,
  s: { running: boolean; adding: boolean; at: number; ok: boolean | null; saveFailed: boolean },
): StepState {
  if (i >= STEPS.length) return s.adding ? "active" : s.saveFailed ? "failed" : "pending";
  if (s.running) return i < s.at ? "done" : i === s.at ? "active" : "pending";
  if (s.ok) return "done";
  return i < s.at ? "done" : i === s.at ? "failed" : "pending";
}

export interface Verdict {
  ok: boolean;
  line: string;
  detail?: string;
}

/** A finished test in plain words. */
export function verdict(r: PackageTestResult, registry: Registry): Verdict {
  switch (r.result) {
    case "ok":
      return { ok: true, line: `Works: ${r.tool_count} ${r.tool_count === 1 ? "tool" : "tools"}` };
    case "choose_command":
      return { ok: false, line: "This package has more than one program.", detail: "Pick one under More options, then test again." };
    case "not_found":
      return { ok: false, line: "Couldn't find it", detail: r.detail };
    case "install_failed":
      return {
        ok: false,
        line: "Couldn't install",
        detail: `Check the package name and your internet connection. ${r.detail.split("\n")[0]}`,
      };
    case "start_failed":
      return { ok: false, line: r.phase === "install" ? "Couldn't install" : "Couldn't start it", detail: r.detail };
    case "exited":
      return {
        ok: false,
        line: "It stopped right away",
        detail: "If its instructions mention a key or token, add it under Settings and test again.",
      };
    case "not_mcp":
      return {
        ok: false,
        line: "It started, but didn't answer like an MCP server",
        detail: "Check the package name; some packages need an option to start in server mode.",
      };
    case "timeout":
      return {
        ok: false,
        line: "It took too long to answer",
        detail:
          r.phase === "install"
            ? `The install didn't finish in 10 minutes. Check your internet connection.`
            : r.phase === "hello"
              ? `It didn't say hello within 25 seconds.${registry === "pypi" ? " A first Python run can be slow; try again." : ""}`
              : "It didn't list its tools within 30 seconds.",
      };
    case "looks_like_http":
      return {
        ok: false,
        line: "This one runs as a web server",
        detail: `It started, but it opened a web address${r.port !== null ? ` on port ${r.port}` : ""} instead of talking to mcpwarp directly. mcpwarp can run it that way.`,
      };
    case "port_in_use":
      return {
        ok: false,
        line: `Port ${r.port} is taken`,
        detail: `Another program on this computer is using port ${r.port}, so mcpwarp didn't start it there. Close that program, or set another port under More options (or leave Port empty) and test again.`,
      };
    case "not_listening":
      return {
        ok: false,
        line: "Its web address never opened",
        detail: `It started, but nothing answered on port ${r.port} within 25 seconds. If its instructions name a port, set it under More options and test again, or check its instructions (README) for what it needs.`,
      };
    case "no_endpoint":
      return {
        ok: false,
        line: "It started, but didn't answer like an MCP server",
        detail: `Something answers on port ${r.port}, but not at ${r.tried.length > 0 ? r.tried.join(" or ") : "/mcp"}. If its instructions give a different path, set it under More options and test again, or check its instructions (README).`,
      };
    case "cancelled":
      return { ok: false, line: "Stopped" };
  }
}

/** Whether to offer "Run as web server": the test found a web server instead. */
export function offersWebServer(r: PackageTestResult | null): r is Extract<PackageTestResult, { result: "looks_like_http" }> {
  return r?.result === "looks_like_http";
}

/**
 * Whether "Add server" may offer "Add anyway" after this test: it installed
 * but didn't work, so mcpwarp can keep trying to start it once added. Not
 * for a program this computer won't start: once added it wouldn't either.
 */
export function canAddAnyway(r: PackageTestResult): boolean {
  switch (r.result) {
    case "exited":
    case "not_mcp":
    case "looks_like_http":
    case "not_listening":
    case "no_endpoint":
      return true;
    case "timeout":
      return r.phase !== "install";
    default:
      return false;
  }
}

/**
 * What to ask npm's search for, or `null`: only a partly typed name (no
 * snippet, no version yet), two characters or more.
 */
export function suggestText(input: string): string | null {
  const s = input.trim();
  if (s.length < 2 || s.length > 214 || isSnippet(s)) return null;
  if (!/^@?[A-Za-z0-9\-._~/]+$/.test(s) || s.lastIndexOf("@") > 0) return null;
  return s;
}

export interface ListMove {
  /** The highlighted option afterwards; -1 for none. */
  active: number;
  /** The option to pick (Enter on a highlighted one). */
  pick?: number;
  /** Esc: close the list. */
  close?: boolean;
  /** The key was for the list: stop it there (no Esc for the sheet, no caret move). */
  handled: boolean;
}

/**
 * The suggestion list's keyboard model, for an open list of `count`
 * options with `active` highlighted (-1 for none): Down and Up move and
 * wrap, Enter picks the highlighted one, Esc closes the list.
 */
export function listKey(key: string, active: number, count: number): ListMove {
  if (count === 0) return { active: -1, handled: false };
  switch (key) {
    case "ArrowDown":
      return { active: active < 0 || active >= count - 1 ? 0 : active + 1, handled: true };
    case "ArrowUp":
      return { active: active <= 0 || active >= count ? count - 1 : active - 1, handled: true };
    case "Enter":
      return active >= 0 && active < count ? { active, pick: active, handled: true } : { active, handled: false };
    case "Escape":
      return { active: -1, close: true, handled: true };
    default:
      return { active, handled: false };
  }
}
