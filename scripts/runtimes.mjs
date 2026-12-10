#!/usr/bin/env node
// Bundled Node.js and uv runtimes (docs/PHASE3.md §3). Plain Node 24, no deps.
//
//   node scripts/runtimes.mjs fetch  [--target <t>]   download, verify, stage
//   node scripts/runtimes.mjs check  [--target <t>]   report what is staged (also `--check`)
//   node scripts/runtimes.mjs update --node <v> --uv <v> [--no-gpg]
//                                                     rewrite the lock from upstream
//
// <t> is a stage name (darwin-arm64, win32-arm64, win32-x64, linux-arm64,
// linux-x64) or a Rust target triple; default TAURI_ENV_TARGET_TRIPLE (set by
// the Tauri CLI for beforeBuildCommand), else the host. Whichever it is, it
// is staged into src-tauri/runtimes/current/, which `bundle.resources` maps.
//
// Archives are untrusted: each is extracted into its own new directory under
// src-tauri/runtimes/cache/, only the files we need are copied out, and
// nothing inside them is ever run here.

import { createHash, randomBytes } from "node:crypto";
import { createReadStream, createWriteStream, existsSync } from "node:fs";
import fs from "node:fs/promises";
import path from "node:path";
import { Readable } from "node:stream";
import { pipeline } from "node:stream/promises";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const LOCK = path.join(ROOT, "scripts", "runtimes.lock.json");
const RUNTIMES = path.join(ROOT, "src-tauri", "runtimes");
const CACHE = path.join(RUNTIMES, "cache");
/** The one stage; its runtimes.json names the target it holds. */
const CURRENT = path.join(RUNTIMES, "current");
/** Per request, including the body: a stalled download fails instead of hanging the build. */
const DOWNLOAD_TIMEOUT_MS = 10 * 60 * 1000;

/** Every target a runtimes stage exists for (PHASE3.md §9, decision 4, plus Windows and Linux arm64). */
const TARGETS = {
  "darwin-arm64": {
    triple: "aarch64-apple-darwin",
    node: (v) => `node-v${v}-darwin-arm64.tar.gz`,
    uv: "uv-aarch64-apple-darwin.tar.gz",
  },
  "win32-x64": {
    triple: "x86_64-pc-windows-msvc",
    node: (v) => `node-v${v}-win-x64.zip`,
    uv: "uv-x86_64-pc-windows-msvc.zip",
  },
  "linux-x64": {
    triple: "x86_64-unknown-linux-gnu",
    node: (v) => `node-v${v}-linux-x64.tar.gz`,
    uv: "uv-x86_64-unknown-linux-gnu.tar.gz",
  },
  "linux-arm64": {
    triple: "aarch64-unknown-linux-gnu",
    node: (v) => `node-v${v}-linux-arm64.tar.gz`,
    uv: "uv-aarch64-unknown-linux-gnu.tar.gz",
  },
  "win32-arm64": {
    triple: "aarch64-pc-windows-msvc",
    node: (v) => `node-v${v}-win-arm64.zip`,
    uv: "uv-aarch64-pc-windows-msvc.zip",
  },
};

const nodeUrl = (v, file) => `https://nodejs.org/dist/v${v}/${file}`;
const uvUrl = (v, file) => `https://github.com/astral-sh/uv/releases/download/${v}/${file}`;
const SHA256 = /^[0-9a-f]{64}$/;

/** Paths inside a stage, relative to it. */
function layout(target) {
  const win = target.startsWith("win32-");
  const npm = win ? "node/node_modules/npm" : "node/lib/node_modules/npm";
  return {
    node: {
      exe: win ? "node/node.exe" : "node/bin/node",
      npm_cli: `${npm}/bin/npm-cli.js`,
      npx_cli: `${npm}/bin/npx-cli.js`,
      // `npm`/`npx` on the child's PATH, for servers and scripts that call them by name.
      npm: win ? "node/npm.cmd" : "node/bin/npm",
      npx: win ? "node/npx.cmd" : "node/bin/npx",
    },
    uv: { exe: win ? "uv/uv.exe" : "uv/uv", uvx: win ? "uv/uvx.exe" : "uv/uvx" },
  };
}

/** An expected failure: printed as one line, no stack. Thrown, so `finally` blocks clean up. */
class Fail extends Error {}
function fail(msg) {
  throw new Fail(msg);
}

function parseArgs(argv) {
  const rest = argv[0]?.startsWith("--") ? argv : argv.slice(1);
  const opts = { cmd: argv[0]?.startsWith("--") ? "fetch" : (argv[0] ?? "fetch") };
  for (let i = 0; i < rest.length; i++) {
    const a = rest[i];
    if (a === "--no-gpg") opts.noGpg = true;
    else if (a === "--check") opts.cmd = "check";
    else if (["--target", "--node", "--uv"].includes(a)) {
      if (rest[i + 1] === undefined) fail(`${a} needs a value`);
      opts[a.slice(2)] = rest[++i];
    } else fail(`unknown argument ${a}`);
  }
  return opts;
}

function hostTarget() {
  return `${process.platform}-${process.arch}`;
}

function resolveTarget(given) {
  const t = given ?? process.env.TAURI_ENV_TARGET_TRIPLE ?? hostTarget();
  if (TARGETS[t]) return t;
  const byTriple = Object.entries(TARGETS).find(([, v]) => v.triple === t);
  if (byTriple) return byTriple[0];
  fail(`no bundled runtimes for ${t}; supported: ${Object.keys(TARGETS).join(", ")}`);
}

async function readLock() {
  const lock = JSON.parse(await fs.readFile(LOCK, "utf8"));
  if (lock.v !== 1) fail(`unsupported lock version ${lock.v}`);
  return lock;
}

async function sha256File(file) {
  const h = createHash("sha256");
  await pipeline(createReadStream(file), h);
  return h.digest("hex");
}

async function download(url, dest) {
  const tmp = `${dest}.part-${randomBytes(4).toString("hex")}`;
  try {
    const res = await fetch(url, { redirect: "follow", signal: AbortSignal.timeout(DOWNLOAD_TIMEOUT_MS) });
    if (!res.ok || !res.body) fail(`GET ${url}: HTTP ${res.status}`);
    await pipeline(Readable.fromWeb(res.body), createWriteStream(tmp));
    await fs.rename(tmp, dest);
  } catch (e) {
    await fs.rm(tmp, { force: true });
    if (e instanceof Fail) throw e;
    fail(`GET ${url}: ${e.name === "TimeoutError" ? "timed out" : e.message}`);
  }
}

async function fetchText(url) {
  let res;
  try {
    res = await fetch(url, { redirect: "follow", signal: AbortSignal.timeout(DOWNLOAD_TIMEOUT_MS) });
  } catch (e) {
    fail(`GET ${url}: ${e.name === "TimeoutError" ? "timed out" : e.message}`);
  }
  if (!res.ok) fail(`GET ${url}: HTTP ${res.status}`);
  return res.text();
}

/** The archive in the cache, downloaded if needed; fails on a checksum mismatch. */
async function cached(url, file, sha256) {
  await fs.mkdir(CACHE, { recursive: true });
  const dest = path.join(CACHE, file);
  if (existsSync(dest) && (await sha256File(dest)) === sha256) return dest;
  console.log(`runtimes: downloading ${url}`);
  await download(url, dest);
  const got = await sha256File(dest);
  if (got !== sha256) {
    await fs.rm(dest, { force: true });
    fail(`checksum mismatch for ${file}\n  lock:       ${sha256}\n  downloaded: ${got}\nThe file was deleted. Fix the lock with \`pnpm runtimes:update\` only after checking why.`);
  }
  return dest;
}

/** Windows' own bsdtar, never whatever `tar` comes first on PATH (Git's GNU tar can't read zip). */
function tarCommand() {
  if (process.platform !== "win32") return "tar";
  return path.join(process.env.SystemRoot ?? "C:\\Windows", "System32", "tar.exe");
}

/** Extracts into a new, empty directory and returns it. */
async function extract(archive) {
  const dir = path.join(CACHE, `x-${path.basename(archive)}-${randomBytes(4).toString("hex")}`);
  await fs.mkdir(dir);
  // bsdtar (macOS, Windows 10+) reads zip; GNU tar doesn't, so Linux uses unzip.
  const zipOnLinux = archive.endsWith(".zip") && process.platform === "linux";
  const [cmd, args] = zipOnLinux
    ? ["unzip", ["-q", archive, "-d", dir]]
    : [tarCommand(), [archive.endsWith(".zip") ? "-xf" : "-xzf", archive, "-C", dir]];
  const r = spawnSync(cmd, args, { stdio: "inherit" });
  if (r.status !== 0) {
    await fs.rm(dir, { recursive: true, force: true });
    fail(`extracting ${path.basename(archive)} failed (${cmd} exit ${r.status ?? r.error})`);
  }
  return dir;
}

/** The single top-level directory of an extracted archive. */
async function single(dir) {
  const entries = await fs.readdir(dir);
  if (entries.length !== 1) fail(`expected one top-level folder in ${dir}, found ${entries.join(", ")}`);
  return path.join(dir, entries[0]);
}

async function copyIn(from, to) {
  await fs.mkdir(path.dirname(to), { recursive: true });
  await fs.cp(from, to, { recursive: true, verbatimSymlinks: true, errorOnExist: true, force: false });
}

/** Resource copying doesn't keep symlinks reliably, and one could point outside. */
async function rejectSymlinks(dir) {
  for (const e of await fs.readdir(dir, { withFileTypes: true, recursive: true })) {
    if (e.isSymbolicLink()) fail(`unexpected symlink in the stage: ${path.join(e.parentPath, e.name)}`);
  }
}

async function sizeOf(p) {
  const st = await fs.lstat(p);
  if (!st.isDirectory()) return st.size;
  let total = 0;
  for (const e of await fs.readdir(p, { withFileTypes: true, recursive: true })) {
    if (e.isFile()) total += (await fs.lstat(path.join(e.parentPath, e.name))).size;
  }
  return total;
}

const mb = (n) => `${(n / 1024 / 1024).toFixed(1)} MB`;

/**
 * A regular-file stand-in for upstream's `bin/npm` / `bin/npx` symlinks.
 * The folder comes from `$0` by parameter expansion, so it works with a
 * PATH that lacks `dirname`; `dirname` only for a slash-less `$0`.
 */
function shim(cli) {
  return `#!/bin/sh
# Written by scripts/runtimes.mjs: runs the bundled npm without a symlink.
case $0 in
  */*) bin=\${0%/*} ;;
  *) bin=$(dirname "$0") ;;
esac
exec "$bin/node" "$bin/../lib/node_modules/npm/bin/${cli}" "$@"
`;
}

/**
 * Node: the binary, npm, `npm`/`npx` launchers and the license. Everything
 * else (headers, docs, corepack, symlinks) stays out.
 */
async function stageNode(target, extracted, stage) {
  const src = await single(extracted);
  const l = layout(target);
  const win = target.startsWith("win32-");
  const npmSrc = win ? "node_modules/npm" : "lib/node_modules/npm";
  const npmDst = path.dirname(path.dirname(l.node.npm_cli));
  await copyIn(path.join(src, win ? "node.exe" : "bin/node"), path.join(stage, l.node.exe));
  await copyIn(path.join(src, npmSrc), path.join(stage, npmDst));
  await copyIn(path.join(src, "LICENSE"), path.join(stage, "node/LICENSE"));
  if (win) {
    // Upstream's launchers find node.exe and node_modules\npm next to themselves.
    await copyIn(path.join(src, "npm.cmd"), path.join(stage, l.node.npm));
    await copyIn(path.join(src, "npx.cmd"), path.join(stage, l.node.npx));
  } else {
    await fs.writeFile(path.join(stage, l.node.npm), shim("npm-cli.js"), { mode: 0o755 });
    await fs.writeFile(path.join(stage, l.node.npx), shim("npx-cli.js"), { mode: 0o755 });
  }
  // npm's own docs and man pages; `npm help` is never called.
  for (const d of ["docs", "man"]) await fs.rm(path.join(stage, npmDst, d), { recursive: true, force: true });
}

/** uv: `uv` and `uvx` only (the Windows `uvw.exe` GUI variant stays out). */
async function stageUv(target, extracted, stage) {
  const win = target.startsWith("win32-");
  // The tarballs have one folder; the Windows zip has the files at the top.
  const entries = await fs.readdir(extracted);
  const src = !win && entries.length === 1 ? path.join(extracted, entries[0]) : extracted;
  const l = layout(target);
  for (const [name, dst] of [[win ? "uv.exe" : "uv", l.uv.exe], [win ? "uvx.exe" : "uvx", l.uv.uvx]]) {
    await copyIn(path.join(src, name), path.join(stage, dst));
  }
  for (const f of await fs.readdir(src)) {
    if (/^LICENSE/i.test(f)) await copyIn(path.join(src, f), path.join(stage, "uv", f));
  }
}

function manifest(target, lock) {
  const l = layout(target);
  return {
    v: 1,
    target,
    // The app loads a stage only when this is the triple it was built for.
    triple: TARGETS[target].triple,
    node: { version: lock.node.version, sha256: lock.node.artifacts[target].sha256, ...l.node },
    uv: { version: lock.uv.version, sha256: lock.uv.artifacts[target].sha256, ...l.uv },
  };
}

async function readManifest(dir) {
  try {
    return JSON.parse(await fs.readFile(path.join(dir, "runtimes.json"), "utf8"));
  } catch {
    return null;
  }
}

/** A regular file with an exec bit (Windows has none to check). */
async function runnable(file, win) {
  try {
    const st = await fs.stat(file);
    return st.isFile() && (win || (st.mode & 0o111) !== 0);
  } catch {
    return false;
  }
}

/** Whether `dir` holds exactly what the lock (and this script's shims) ask for. */
async function staged(dir, want) {
  const have = await readManifest(dir);
  if (!have || JSON.stringify(have) !== JSON.stringify(want)) return false;
  const win = want.target.startsWith("win32-");
  const n = have.node;
  for (const f of [n.npm_cli, n.npx_cli]) if (!existsSync(path.join(dir, f))) return false;
  for (const f of [n.exe, n.npm, n.npx, have.uv.exe, have.uv.uvx]) {
    if (!(await runnable(path.join(dir, f), win))) return false;
  }
  if (!win) {
    // A shim from an older script is restaged.
    for (const [f, cli] of [[n.npm, "npm-cli.js"], [n.npx, "npx-cli.js"]]) {
      if ((await fs.readFile(path.join(dir, f), "utf8")) !== shim(cli)) return false;
    }
  }
  return true;
}

function sign(stage, target) {
  if (!target.startsWith("darwin-") || process.platform !== "darwin") return;
  const r = spawnSync("sh", [path.join(ROOT, "scripts", "sign-runtimes.sh"), stage], { stdio: "inherit" });
  if (r.status !== 0) fail("signing the runtimes failed");
}

async function cmdFetch(opts) {
  const target = resolveTarget(opts.target);
  const lock = await readLock();
  for (const rt of ["node", "uv"]) {
    if (!lock[rt]?.artifacts?.[target]) fail(`the lock has no ${rt} entry for ${target}`);
  }
  const t = TARGETS[target];
  const want = manifest(target, lock);
  // The manifest names the target, so another platform's stage is replaced.
  if (await staged(CURRENT, want)) {
    console.log(`runtimes: ${target} already staged (node ${want.node.version}, uv ${want.uv.version})`);
    sign(CURRENT, target);
    return;
  }
  const nodeFile = t.node(lock.node.version);
  const uvFile = t.uv;
  if (lock.node.artifacts[target].file !== nodeFile || lock.uv.artifacts[target].file !== uvFile) {
    fail(`the lock's file names for ${target} don't match version ${lock.node.version}/${lock.uv.version}`);
  }
  const nodeArchive = await cached(nodeUrl(lock.node.version, nodeFile), nodeFile, lock.node.artifacts[target].sha256);
  const uvArchive = await cached(uvUrl(lock.uv.version, uvFile), uvFile, lock.uv.artifacts[target].sha256);

  const tmp = path.join(CACHE, `stage-${target}-${randomBytes(4).toString("hex")}`);
  const extracted = [];
  try {
    await fs.mkdir(tmp);
    const nx = await extract(nodeArchive);
    extracted.push(nx);
    await stageNode(target, nx, tmp);
    const ux = await extract(uvArchive);
    extracted.push(ux);
    await stageUv(target, ux, tmp);
    await rejectSymlinks(tmp);
    await fs.writeFile(path.join(tmp, "runtimes.json"), `${JSON.stringify(want, null, 2)}\n`);
    // Keeps the resource path valid on a fresh clone (committed).
    await fs.writeFile(path.join(tmp, ".keep"), "");
    await fs.rm(CURRENT, { recursive: true, force: true });
    await fs.rename(tmp, CURRENT);
  } finally {
    for (const d of [tmp, ...extracted]) await fs.rm(d, { recursive: true, force: true });
  }
  console.log(`runtimes: staged ${target} in ${path.relative(ROOT, CURRENT)}`);
  await report(CURRENT);
  sign(CURRENT, target);
}

async function report(dir) {
  const m = await readManifest(dir);
  if (!m) {
    console.log(`${path.relative(ROOT, dir)}: nothing staged`);
    return false;
  }
  const node = await sizeOf(path.join(dir, "node"));
  const uv = await sizeOf(path.join(dir, "uv"));
  console.log(`${m.target}: node ${m.node.version} (${mb(node)}), uv ${m.uv.version} (${mb(uv)}), total ${mb(node + uv)}`);
  return true;
}

async function cmdCheck(opts) {
  const target = resolveTarget(opts.target);
  const lock = await readLock();
  await report(CURRENT);
  const ok = lock.node.artifacts[target] && lock.uv.artifacts[target] && (await staged(CURRENT, manifest(target, lock)));
  console.log(ok ? `${target}: matches the lock` : `${target}: missing or out of date; run \`pnpm runtimes --target ${target}\``);
  if (!ok) process.exitCode = 1;
}

/**
 * Node's active release keys, as https://github.com/nodejs/release-keys
 * publishes them for gpgv, pinned to a commit and a checksum so a change
 * to the keyring is a reviewed diff here too.
 */
const NODE_KEYRING = {
  url: "https://raw.githubusercontent.com/nodejs/release-keys/481637f813e912c4aa3622d7964ab426c97b8e8d/gpg-only-active-keys/pubring.kbx",
  sha256: "140f2ad5260fd62773b6243ce8e1d3009645d558f121b8262c55e383dc285932",
};

function hasGpgv() {
  return spawnSync("gpgv", ["--version"], { stdio: "ignore" }).status === 0;
}

/** Checks SHASUMS256.txt against its detached signature with gpgv; never touches the user's keyring. */
async function verifyNodeSums(version, shasums) {
  if (!hasGpgv()) fail("gpgv is needed to check Node's SHASUMS256.txt; install GnuPG or pass --no-gpg");
  await fs.mkdir(CACHE, { recursive: true });
  const dir = path.join(CACHE, `gpg-${randomBytes(4).toString("hex")}`);
  await fs.mkdir(dir);
  try {
    const sums = path.join(dir, "SHASUMS256.txt");
    const keyring = path.join(dir, "pubring.kbx");
    await fs.writeFile(sums, shasums);
    await download(nodeUrl(version, "SHASUMS256.txt.sig"), `${sums}.sig`);
    await download(NODE_KEYRING.url, keyring);
    const got = await sha256File(keyring);
    if (got !== NODE_KEYRING.sha256) fail(`Node's release keyring changed (sha256 ${got}); review it and update NODE_KEYRING`);
    const r = spawnSync("gpgv", ["--keyring", keyring, `${sums}.sig`, sums], { stdio: "inherit" });
    if (r.status !== 0) fail("Node's SHASUMS256.txt signature didn't verify against the Node release keys.");
  } finally {
    await fs.rm(dir, { recursive: true, force: true });
  }
}

async function cmdUpdate(opts) {
  if (!opts.node || !opts.uv) fail("update needs --node <version> and --uv <version>");
  const shasums = await fetchText(nodeUrl(opts.node, "SHASUMS256.txt"));
  if (opts.noGpg) console.warn("runtimes: skipping the GPG check of Node's SHASUMS256.txt (--no-gpg)");
  else await verifyNodeSums(opts.node, shasums);
  const sumOf = (file) => {
    const line = shasums.split("\n").find((l) => l.trim().endsWith(`  ${file}`));
    if (!line) fail(`${file} is not in Node's SHASUMS256.txt`);
    const sum = line.split(/\s+/)[0];
    if (!SHA256.test(sum)) fail(`bad checksum line for ${file} in Node's SHASUMS256.txt`);
    return sum;
  };
  const lock = { v: 1, node: { version: opts.node, artifacts: {} }, uv: { version: opts.uv, artifacts: {} } };
  for (const [target, t] of Object.entries(TARGETS)) {
    const nodeFile = t.node(opts.node);
    lock.node.artifacts[target] = { file: nodeFile, sha256: sumOf(nodeFile) };
    const uvSum = (await fetchText(uvUrl(opts.uv, `${t.uv}.sha256`))).trim().split(/\s+/)[0];
    if (!SHA256.test(uvSum)) fail(`bad checksum file for ${t.uv}`);
    lock.uv.artifacts[target] = { file: t.uv, sha256: uvSum };
  }
  await fs.writeFile(LOCK, `${JSON.stringify(lock, null, 2)}\n`);
  console.log(`runtimes: lock written for node ${opts.node}, uv ${opts.uv}; review the diff`);
}

try {
  const opts = parseArgs(process.argv.slice(2));
  const run = { fetch: cmdFetch, check: cmdCheck, update: cmdUpdate }[opts.cmd];
  if (!run) fail(`unknown command ${opts.cmd}; use fetch, check or update`);
  await run(opts);
} catch (e) {
  console.error(`runtimes: ${e instanceof Fail ? e.message : (e.stack ?? String(e))}`);
  process.exitCode = 1;
}
