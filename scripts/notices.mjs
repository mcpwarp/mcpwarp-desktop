#!/usr/bin/env node
// Writes src-tauri/notices/THIRD-PARTY-NOTICES.txt, which `bundle.resources`
// ships in every installer (docs/RELEASING.md, "Third-party notices").
// Plain Node 24, no deps; the same file for every target, byte for byte.
//
//   node scripts/notices.mjs        after `pnpm runtimes` and `pnpm build`
//
// Sources: LICENSE; the staged runtimes' runtimes.json; the fixed texts in
// scripts/notices/; `cargo about` (about.toml) for the crate licences,
// narrowed to the crates `cargo tree` says the app links on the release
// targets, with each crate's own licence file where cargo-about only has
// the standard text; and Vite's licence JSON for the bundled JavaScript.

import { existsSync } from "node:fs";
import fs from "node:fs/promises";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const FIXED = path.join(ROOT, "scripts", "notices");
const ABOUT_TOML = path.join(ROOT, "about.toml");
const CARGO_ABOUT_VERSION = "0.9.3";
/** `build.license` in vite.config.ts, under the client build's outDir (never copied to build/). */
const VITE_LICENSES = path.join(ROOT, ".svelte-kit", "output", "client", ".vite", "license.json");
const LOCK = path.join(ROOT, "scripts", "runtimes.lock.json");
const STAGE = path.join(ROOT, "src-tauri", "runtimes", "current");
const OUT_DIR = path.join(ROOT, "src-tauri", "notices");
const OUT = path.join(OUT_DIR, "THIRD-PARTY-NOTICES.txt");
/** The app crate; its normal dependency tree is what the executable links. */
const APP_CRATE = "mcpwarp";
/**
 * scripts/notices/webview2-sdk-LICENSE.txt is the LICENSE.txt of the NuGet
 * package whose WebView2LoaderStatic.lib this webview2-com-sys vendors
 * (byte-identical). Another version may vendor another SDK: check it, then
 * update both.
 */
const WEBVIEW2 = { crate: "webview2-com-sys 0.39.1", sdk: "1.0.3800.47" };
/** The uv release scripts/notices/uv-LICENSE-MIT was fetched from (its tag on astral-sh/uv). */
const UV_LICENSE_VERSION = "0.12.19";
/** Root files that may hold a crate's licence. */
const LICENCE_FILE = /^(licen[cs]e|copying|copyright)/i;

class Fail extends Error {}
function fail(msg) {
  throw new Fail(msg);
}

function run(cmd, args) {
  const r = spawnSync(cmd, args, { cwd: ROOT, encoding: "utf8", maxBuffer: 256 * 1024 * 1024, stdio: ["ignore", "pipe", "inherit"], env: { ...process.env, CARGO_TERM_COLOR: "never" } });
  if (r.error) fail(`${cmd} ${args[0]}: ${r.error.message}`);
  if (r.status !== 0) fail(`\`${cmd} ${args.join(" ")}\` exited with ${r.status}`);
  return r.stdout;
}

function checkCargoAbout() {
  const r = spawnSync("cargo", ["about", "--version"], { cwd: ROOT, encoding: "utf8" });
  const have = r.status === 0 ? r.stdout.trim() : "not installed";
  if (have !== `cargo-about ${CARGO_ABOUT_VERSION}`) {
    fail(`cargo-about ${CARGO_ABOUT_VERSION} is required (found: ${have}); install it with\n  cargo install cargo-about --locked --features cli --version ${CARGO_ABOUT_VERSION}`);
  }
}

/** A string array of about.toml (`targets`, `accepted`), so every tool here reads the same lists. */
async function aboutList(key) {
  const m = new RegExp(`^${key}\\s*=\\s*\\[([^\\]]*)\\]`, "m").exec(await fs.readFile(ABOUT_TOML, "utf8"));
  const list = m ? [...m[1].matchAll(/"([^"]+)"/g)].map((t) => t[1]) : [];
  if (list.length === 0) fail(`about.toml has no \`${key}\``);
  return list;
}

/**
 * "name version" of every crates.io crate the app links on any of the
 * targets (no build deps, no proc macros, no workspace members). A git or
 * path dependency fails: its licence would go unlisted.
 */
function linkedCrates(targets) {
  const meta = JSON.parse(run("cargo", ["metadata", "--format-version", "1", "--no-deps", "--locked"]));
  const workspace = new Set(meta.packages.map((p) => `${p.name} ${p.version}`));
  const out = run("cargo", [
    "tree", "--locked", "--color", "never", "-p", APP_CRATE, "-e", "normal,no-proc-macro",
    ...targets.flatMap((t) => ["--target", t]),
    "--prefix", "none", "--format", "{p}",
  ]);
  const linked = new Set();
  for (const line of out.split("\n")) {
    if (!line.trim()) continue;
    // `name vX`, then `(<path, git url or registry>)` for anything not from crates.io, then `(*)` for a repeat.
    const m = /^(\S+) v(\S+)(?: \((?!\*\))(.+?)\))?(?: \(\*\))?$/.exec(line.trim());
    if (!m) fail(`unexpected \`cargo tree\` line: ${line}`);
    const key = `${m[1]} ${m[2]}`;
    if (workspace.has(key)) continue;
    if (m[3]) fail(`${key} comes from ${m[3]}, not crates.io; the notices only cover crates.io crates`);
    linked.add(key);
  }
  if (linked.size === 0) fail("`cargo tree` listed no crates");
  const webview2 = [...linked].filter((k) => k.startsWith("webview2-com-sys "));
  if (webview2.length !== 1 || webview2[0] !== WEBVIEW2.crate) {
    fail(`the WebView2 SDK licence was checked for ${WEBVIEW2.crate}, the app links ${webview2.join(", ") || "none"}; see WEBVIEW2 in this script`);
  }
  return linked;
}

/** CRLF to LF, no trailing whitespace at the ends of lines or of the text. */
function clean(text) {
  return text.replace(/\r\n?/g, "\n").replace(/[ \t]+$/gm, "").replace(/^\n+|\n+$/g, "");
}

/**
 * Full-text markers of each licence a crate's file may be: phrases only the
 * licence text itself has, not a notice or header that points at it.
 */
const LICENCE_TEXTS = {
  "Apache-2.0": ["apache license", "version 2.0, january 2004", "terms and conditions for use, reproduction, and distribution"],
  "MPL-2.0": ["mozilla public license version 2.0", "1. definitions", "exhibit a - source code form license notice"],
  "BSL-1.0": ["boost software license - version 1.0", "to any person or organization obtaining a copy"],
  "Unicode-3.0": ["unicode license v3", "obtaining a copy of data files"],
  "CC0-1.0": ["cc0 1.0 universal", "statement of purpose"],
  MIT: ["permission is hereby granted, free of charge, to any person obtaining a copy of this software", "shall be included in all copies or substantial portions of the software"],
  "MIT-0": ["permission is hereby granted, free of charge, to any person obtaining a copy of this software", "!shall be included in all copies"],
  ISC: ["permission to use, copy, modify, and", "distribute this software for any purpose with or without fee is hereby granted, provided that the above copyright notice and this permission notice appear in all copies"],
  "0BSD": ["permission to use, copy, modify, and", "distribute this software for any purpose with or without fee is hereby granted.", "!provided that the above copyright notice"],
  Zlib: ["this software is provided 'as-is'", "altered source versions must be plainly marked", "this notice may not be removed or altered"],
  "BSD-4-Clause": ["redistribution and use in source and binary forms", "all advertising materials mentioning features or use of this software"],
  "BSD-3-Clause": ["redistribution and use in source and binary forms", "redistributions of source code must retain", "redistributions in binary form must reproduce", "!all advertising materials", "/neither the name|may not be used to endorse or promote"],
  "BSD-2-Clause": ["redistribution and use in source and binary forms", "redistributions of source code must retain", "redistributions in binary form must reproduce", "!all advertising materials", "!endorse or promote"],
};

/** The licence a file's text is, by LICENCE_TEXTS; null when it is none of them, or has the markers of several. */
function classify(text) {
  const t = text.toLowerCase().replace(/\s+/g, " ");
  const has = (m) => (m.startsWith("!") ? !t.includes(m.slice(1)) : m.startsWith("/") ? new RegExp(m.slice(1)).test(t) : t.includes(m));
  const ids = Object.entries(LICENCE_TEXTS).filter(([, markers]) => markers.every(has)).map(([id]) => id);
  return ids.length === 1 ? ids[0] : null;
}

/** The licences of an `A OR B OR C` expression (also the old `A/B`); null for anything with AND or parentheses. */
function alternatives(expr) {
  if (!expr || /\bAND\b|\(|\bWITH\b/.test(expr)) return null;
  return expr.split(/\s+OR\s+|\//).map((s) => s.trim());
}

/** cargo-about's standard texts start with a template copyright line; it is no one's notice. */
const stripTemplate = (text) => clean(text.split("\n").filter((l) => !/<year>|<copyright holders>|<owner>/.test(l)).join("\n"));

const byName = (a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : a.version < b.version ? -1 : a.version > b.version ? 1 : 0);
const crateUrl = (c) => c.repository ?? c.homepage ?? `https://crates.io/crates/${c.name}/${c.version}`;
const rule = "-".repeat(78);

/**
 * Each linked crate's licence texts. Where cargo-about only has the standard
 * text (it didn't recognise the crate's file), the crate's own file for that
 * licence is used; if the crate has none for it but one for another licence
 * its expression offers, that one is chosen. A crate with licence files that
 * match neither fails; one with no licence file keeps the standard text,
 * marked as such.
 */
async function crateLicences(about, linked, accepted) {
  const names = new Map(about.licenses.map((l) => [l.id, l.name]));
  const perCrate = new Map();
  for (const lic of about.licenses) {
    for (const { crate: c } of lic.used_by) {
      const key = `${c.name} ${c.version}`;
      if (!c.source || !linked.has(key)) continue;
      if (!perCrate.has(key)) perCrate.set(key, { crate: c, texts: [] });
      perCrate.get(key).texts.push({ id: lic.id, text: clean(lic.text), fromFile: lic.source_path != null });
    }
  }
  const uncovered = [...linked].filter((k) => !perCrate.has(k));
  if (uncovered.length) fail(`no licence text for: ${uncovered.sort().join(", ")}`);

  for (const [key, entry] of perCrate) {
    if (entry.texts.every((t) => t.fromFile)) continue;
    const dir = path.dirname(entry.crate.manifest_path);
    const files = [];
    for (const f of (await fs.readdir(dir)).sort()) {
      if (!LICENCE_FILE.test(f)) continue;
      const text = clean(await fs.readFile(path.join(dir, f), "utf8"));
      files.push({ f, text, id: classify(text) });
    }
    const texts = [];
    for (const t of entry.texts) {
      if (t.fromFile) {
        texts.push(t);
        continue;
      }
      const own = files.filter((f) => f.id === t.id);
      const offered = alternatives(entry.crate.license) ?? [];
      const other = accepted.flatMap((id) => (offered.includes(id) ? files.filter((f) => f.id === id) : []))[0];
      if (own.length) for (const f of own) texts.push({ id: t.id, text: f.text, fromFile: true });
      else if (other) texts.push({ id: other.id, text: other.text, fromFile: true });
      else if (files.length) fail(`${key} (${entry.crate.license}): none of its licence files (${files.map((f) => f.f).join(", ")}) is a ${t.id} text; check them and the crate's licence`);
      else texts.push({ id: t.id, text: stripTemplate(t.text), fromFile: false });
    }
    entry.texts = texts;
  }
  return { perCrate, names };
}

/** Distinct licence texts, each with the linked crates that use it, plus NOTICE files and MPL source pointers. */
async function rustSection(linked) {
  const accepted = await aboutList("accepted");
  const about = JSON.parse(run("cargo", ["about", "generate", "--format", "json", "--locked", "--fail", "-c", ABOUT_TOML]));
  const known = new Map();
  for (const { package: p } of about.crates) if (p.source) known.set(`${p.name} ${p.version}`, p);
  for (const key of linked) if (!known.has(key)) fail(`cargo about has no entry for the linked crate ${key}`);

  const { perCrate, names } = await crateLicences(about, linked, accepted);
  const groups = new Map();
  for (const { crate: c, texts } of perCrate.values()) {
    for (const t of texts) {
      const g = `${t.fromFile}\n${t.id}\n${t.text}`;
      if (!groups.has(g)) groups.set(g, { ...t, name: names.has(t.id) ? `${names.get(t.id)} (${t.id})` : t.id, crates: new Map() });
      groups.get(g).crates.set(`${c.name} ${c.version}`, c);
    }
  }
  const entries = [...groups.values()].map((e) => ({ ...e, crates: [...e.crates.values()].sort(byName) }));
  if (entries.length === 0) fail("the Rust crates section would be empty");
  // Crates' own texts first, then the standard ones; each by licence, then first crate.
  entries.sort((a, b) => (a.fromFile !== b.fromFile ? (a.fromFile ? -1 : 1) : a.id !== b.id ? (a.id < b.id ? -1 : 1) : byName(a.crates[0], b.crates[0]) || (a.text < b.text ? -1 : 1)));

  const parts = [];
  for (const e of entries) {
    parts.push(rule, e.fromFile ? `${e.name}, used by:` : `${e.name}, standard text; the crate ships no licence file, used by:`);
    for (const c of e.crates) parts.push(`  ${c.name} ${c.version}  ${crateUrl(c)}`);
    if (e.id === "MPL-2.0") {
      parts.push("", "The Source Code Form of each crate above is available, unmodified, as published on crates.io:");
      for (const c of e.crates) parts.push(`  https://static.crates.io/crates/${c.name}/${c.name}-${c.version}.crate`);
    }
    parts.push("", e.text, "");
  }

  const notices = [];
  for (const key of [...linked].sort()) {
    const p = known.get(key);
    const dir = path.dirname(p.manifest_path);
    for (const f of (await fs.readdir(dir)).sort()) {
      if (/^NOTICE/i.test(f)) notices.push(rule, `NOTICE file of ${p.name} ${p.version} (${f}):`, "", clean(await fs.readFile(path.join(dir, f), "utf8")), "");
    }
  }
  const standard = entries.filter((e) => !e.fromFile).flatMap((e) => e.crates.map((c) => `${c.name} ${c.version}`));
  return { count: linked.size, licences: entries.length, standard, body: [...parts, ...notices].join("\n") };
}

async function jsSection() {
  if (!existsSync(VITE_LICENSES)) fail(`${path.relative(ROOT, VITE_LICENSES)} is missing; run \`pnpm build\` first`);
  const pkgs = JSON.parse(await fs.readFile(VITE_LICENSES, "utf8")).sort(byName);
  if (pkgs.length === 0) fail("the JavaScript packages section would be empty");
  const parts = [];
  for (const p of pkgs) {
    if (!p.text || !p.identifier) fail(`the bundled package ${p.name} ${p.version} has no licence ${p.text ? "identifier" : "text"} in Vite's licence list`);
    parts.push(rule, `${p.name} ${p.version} (${p.identifier})`, "", clean(p.text), "");
  }
  return { count: pkgs.length, body: parts.join("\n") };
}

/** Node and uv versions from the stage `pnpm runtimes` made; every installer carries one. */
async function runtimesSection() {
  const lock = JSON.parse(await fs.readFile(LOCK, "utf8"));
  if (lock.uv.version !== UV_LICENSE_VERSION) {
    fail(`scripts/notices/uv-LICENSE-MIT is uv ${UV_LICENSE_VERSION}'s, the lock has uv ${lock.uv.version}: fetch LICENSE-MIT at that tag and update UV_LICENSE_VERSION`);
  }
  let m;
  try {
    m = JSON.parse(await fs.readFile(path.join(STAGE, "runtimes.json"), "utf8"));
  } catch {
    fail(`no staged runtimes in ${path.relative(ROOT, STAGE)}; run \`pnpm runtimes\` first`);
  }
  if (m.node.version !== lock.node.version || m.uv.version !== lock.uv.version) {
    fail(`the staged runtimes (node ${m.node.version}, uv ${m.uv.version}) don't match the lock; run \`pnpm runtimes\``);
  }
  if (!existsSync(path.join(STAGE, "node", "LICENSE"))) fail("the staged runtimes have no node/LICENSE");
  return [
    `Node.js ${m.node.version} (https://nodejs.org/)`,
    "",
    "Node.js and the npm that comes with it are installed with mcpwarp, in the",
    "runtimes/node/ folder next to this file's folder. ../runtimes/node/LICENSE,",
    "seen from this file, holds Node.js's licence and those of the components",
    "built into it, npm among them. The packages bundled with npm carry their",
    "own licence files, in npm's node_modules folder (runtimes/node/lib/",
    "node_modules/npm/node_modules/ on macOS and Linux, runtimes\\node\\",
    "node_modules\\npm\\node_modules\\ on Windows).",
    "",
    rule,
    `uv ${m.uv.version} (https://github.com/astral-sh/uv)`,
    "",
    "uv and uvx are installed with mcpwarp, in ../runtimes/uv/ seen from this",
    "file. uv is licensed under the Apache License, Version 2.0 or the MIT",
    "license, at your option; mcpwarp distributes it under the MIT license:",
    "",
    clean(await fs.readFile(path.join(FIXED, "uv-LICENSE-MIT"), "utf8")),
  ].join("\n");
}

const fixed = async (f) => clean(await fs.readFile(path.join(FIXED, f), "utf8"));

/** The texts the AppImage's Debian copyright files point at (Ubuntu 22.04 base-files 12ubuntu4.7). */
const COMMON_LICENSES = path.join(FIXED, "common-licenses");

async function appImageSection() {
  const texts = [
    ["AppImage type 2 runtime (https://github.com/AppImage/type2-runtime, LICENSE):", "appimage-runtime-LICENSE"],
    ["squashfuse 0.5.2, in the AppImage runtime (https://github.com/vasi/squashfuse, LICENSE):", "squashfuse-LICENSE"],
    ["mimalloc 2.1.7, in the AppImage runtime (https://github.com/microsoft/mimalloc, LICENSE):", "mimalloc-LICENSE"],
    ["musl libc 1.2.5, in the AppImage runtime (https://musl.libc.org/, COPYRIGHT):", "musl-COPYRIGHT"],
    ["zstd 1.5.6, in the AppImage runtime (https://github.com/facebook/zstd, LICENSE):", "zstd-LICENSE"],
    ["AppImageKit, whose AppRun is the AppImage's AppRun.wrapped (https://github.com/AppImage/AppImageKit, LICENSE):", "appimagekit-LICENSE"],
  ];
  const parts = [await fixed("appimage.txt")];
  for (const [title, file] of texts) parts.push("", rule, title, "", await fixed(file));
  parts.push(
    "",
    rule,
    "The Debian copyright files inside the AppImage refer to licence texts in",
    "/usr/share/common-licenses/, which the AppImage doesn't contain. These are",
    "those texts, as Ubuntu 22.04's base-files package (12ubuntu4.7) installs",
    "them there. In that folder GPL is GPL-3, LGPL is LGPL-3 and GFDL is",
    "GFDL-1.3; the GPL-2.0 and GPL-3.0 some files name aren't there, GPL-2 and",
    "GPL-3 are those versions.",
  );
  for (const name of (await fs.readdir(COMMON_LICENSES)).sort()) {
    parts.push("", rule, `/usr/share/common-licenses/${name}:`, "", clean(await fs.readFile(path.join(COMMON_LICENSES, name), "utf8")));
  }
  return parts.join("\n");
}

const tmp = path.join(OUT_DIR, "THIRD-PARTY-NOTICES.txt.part");
try {
  // A copy a crashed run left would otherwise be bundled.
  await fs.rm(tmp, { force: true });
  checkCargoAbout();
  const linked = linkedCrates(await aboutList("targets"));
  const rust = await rustSection(linked);
  const js = await jsSection();
  const sections = [
    ["mcpwarp", clean(await fs.readFile(path.join(ROOT, "LICENSE"), "utf8"))],
    ["Bundled runtimes", await runtimesSection()],
    ["Rust standard library", await fixed("rust-std.txt")],
    ["Windows builds: WebView2 loader", [
      "The Windows builds of mcpwarp statically link WebView2LoaderStatic.lib",
      `from the Microsoft.Web.WebView2 SDK ${WEBVIEW2.sdk} (through the`,
      "webview2-com-sys crate), which is licensed as follows:",
      "",
      await fixed("webview2-sdk-LICENSE.txt"),
    ].join("\n")],
    ["Rust crates", rust.body],
    ["JavaScript packages", js.body],
    ["Linux AppImage: bundled system libraries", await appImageSection()],
  ];
  // scripts/check-notices.sh checks bundled copies against the same list.
  const titles = (await fixed("sections.txt")).split("\n");
  if (titles.join("\n") !== sections.map(([t]) => t).join("\n")) fail("the sections differ from scripts/notices/sections.txt");
  const text = [
    "Third-party notices for mcpwarp",
    "",
    "mcpwarp includes the software listed below. Each section starts with a",
    "line of the form `== <name> ==`.",
    "",
    ...sections.flatMap(([title, body]) => [`== ${title} ==`, "", body, ""]),
  ].join("\n");
  await fs.mkdir(OUT_DIR, { recursive: true });
  await fs.writeFile(tmp, text);
  await fs.rename(tmp, OUT);
  console.log(`notices: wrote ${path.relative(ROOT, OUT)} (${Buffer.byteLength(text)} bytes; ${rust.count} crates under ${rust.licences} licence texts, ${rust.standard.length} with a standard text: ${rust.standard.join(", ") || "none"}; ${js.count} JavaScript packages)`);
} catch (e) {
  await fs.rm(tmp, { force: true });
  console.error(`notices: ${e instanceof Fail ? e.message : (e.stack ?? String(e))}`);
  process.exitCode = 1;
}
