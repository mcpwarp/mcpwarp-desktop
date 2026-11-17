import { describe, expect, it } from "vitest";
import type { PackageTestResult } from "./api";
import {
  canAddAnyway,
  envChanges,
  exactVersion,
  isSnippet,
  listKey,
  normalizePypi,
  offersWebServer,
  packageLabel,
  parseInput,
  stepOf,
  stepState,
  suggestPackageName,
  suggestText,
  validPackageName,
  verdict,
} from "./packages";
// Shared with mcpwarp-core's processes::packages::input, so both sides agree.
import cases from "../../tests/fixtures/package-input.json";

interface Case {
  input: string;
  registry?: string | null;
  package?: string;
  version?: string;
  command?: string;
  args?: string[];
  env?: Record<string, string>;
  name?: string;
  error?: string;
}

describe("parseInput", () => {
  it("matches the shared fixture", () => {
    expect(cases.length).toBeGreaterThan(40);
    for (const c of cases as Case[]) {
      const r = parseInput(c.input);
      const at = `input ${JSON.stringify(c.input)}`;
      if (c.error !== undefined) {
        expect(r.ok, at).toBe(false);
        if (!r.ok) expect(r.kind, at).toBe(c.error);
        continue;
      }
      expect(r.ok, at).toBe(true);
      if (!r.ok) continue;
      expect(r.value, at).toEqual({
        registry: c.registry ?? null,
        package: c.package,
        version: c.version ?? null,
        command: c.command ?? null,
        args: c.args ?? [],
        env: c.env ?? {},
        name: c.name ?? null,
      });
    }
  });

  it("says why in plain words", () => {
    const r = parseInput("docker run mcp/fetch");
    expect(r).toEqual({ ok: false, kind: "docker", message: "Docker servers aren't supported yet." });
  });

  it("tells a name from a snippet", () => {
    expect(isSnippet("mcp-server-fetch")).toBe(false);
    expect(isSnippet("@scope/x@1.0.0")).toBe(false);
    expect(isSnippet("uvx mcp-server-fetch")).toBe(true);
    expect(isSnippet('{"command":"npx"}')).toBe(true);
  });
});

describe("names and versions", () => {
  it("checks names like the registries do", () => {
    expect(validPackageName("npm", "@modelcontextprotocol/server-everything")).toBe(true);
    expect(validPackageName("npm", ".hidden")).toBe(false);
    expect(validPackageName("npm", "a b")).toBe(false);
    expect(validPackageName("pypi", "mcp_server.fetch2")).toBe(true);
    expect(validPackageName("pypi", "@scope/x")).toBe(false);
    expect(validPackageName("pypi", "-x")).toBe(false);
    expect(normalizePypi("A__b.-C")).toBe("a-b-c");
  });

  it("keeps only exact versions", () => {
    for (const v of ["1.2.3", "2025.4.8", "1.0.0-beta.1+build"]) expect(exactVersion("npm", v), v).toBe(true);
    for (const v of ["1.2", "1", "1.2.3.4", "1!2.0", "1.2.3-"]) expect(exactVersion("npm", v), v).toBe(false);
    for (const v of ["1.2.3", "1!2.0", "0.6rc1", "1.0"]) expect(exactVersion("pypi", v), v).toBe(true);
    for (const v of ["", "latest", "^1.2.0", ">=1", "1 2"]) {
      expect(exactVersion("npm", v), v).toBe(false);
      expect(exactVersion("pypi", v), v).toBe(false);
    }
    expect(validPackageName("npm", "-rf")).toBe(false);
    expect(validPackageName("npm", "@-x/y")).toBe(false);
  });

  it("suggests a server name from the package", () => {
    expect(suggestPackageName("@modelcontextprotocol/server-filesystem")).toBe("filesystem");
    expect(suggestPackageName("mcp-server-fetch")).toBe("fetch");
    expect(suggestPackageName("@playwright/mcp")).toBe("mcp");
    expect(suggestPackageName("github-mcp-server")).toBe("github");
    expect(suggestPackageName("Weather_MCP")).toBe("weather");
    expect(suggestPackageName("awslabs.core-mcp-server")).toBe("awslabs-core");
  });

  it("labels a row with registry, name and version", () => {
    expect(
      packageLabel({ type: "package", registry: "npm", package: "@modelcontextprotocol/server-github", version: "2025.4.8" }),
    ).toBe("npm · server-github 2025.4.8");
    expect(packageLabel({ type: "package", registry: "pypi", package: "mcp-server-fetch", version: "2025.4.7" })).toBe(
      "PyPI · mcp-server-fetch 2025.4.7",
    );
  });
});

describe("settings sheet", () => {
  it("keeps saved values unless replaced or removed", () => {
    const saved = ["TOKEN", "OLD", "KEEP"];
    const rows = [
      { name: "TOKEN", value: "new", saved: "TOKEN" },
      { name: "KEEP", value: "", saved: "KEEP" },
      { name: "NEW", value: "" },
      { name: " ", value: "" },
    ];
    expect(envChanges(saved, rows)).toEqual({ env: { TOKEN: "new", NEW: "", OLD: null }, renames: {} });
    expect(envChanges(saved, saved.map((name) => ({ name, value: "", saved: name })))).toEqual({ env: {}, renames: {} });
  });

  it("a renamed setting keeps its value unless a new one is typed", () => {
    const saved = ["TOKEN", "OTHER"];
    expect(
      envChanges(saved, [
        { name: "GITHUB_TOKEN", value: "", saved: "TOKEN" },
        { name: "RENAMED", value: "typed", saved: "OTHER" },
      ]),
    ).toEqual({ env: { RENAMED: "typed", OTHER: null }, renames: { TOKEN: "GITHUB_TOKEN" } });
  });
});

describe("test panel", () => {
  it("maps phases to steps", () => {
    expect(stepOf(null)).toBe(-1);
    expect(stepOf("resolving")).toBe(0);
    expect(stepOf("downloading")).toBe(1);
    expect(stepOf("installing")).toBe(1);
    expect(stepOf("starting")).toBe(2);
    expect(stepOf("listing")).toBe(3);
  });

  it("words results", () => {
    const ok = verdict(
      {
        result: "ok",
        package: "x",
        version: "1",
        server_info: { name: "x", version: "1", protocol_version: null },
        tool_count: 12,
        tool_names: [],
        transport: { mode: "stdio" },
      },
      "npm",
    );
    expect(ok).toEqual({ ok: true, line: "Works: 12 tools" });
    const exited = verdict({ result: "exited", exit: { code: 1, signal: null, uptime_ms: 5 }, log_tail: [] }, "npm");
    expect(exited.line).toBe("It stopped right away");
    expect(exited.ok).toBe(false);
    expect(verdict({ result: "timeout", phase: "hello", log_tail: [] }, "pypi").detail).toContain("Python");
    expect(verdict({ result: "timeout", phase: "hello", log_tail: [] }, "npm").detail).toBe(
      "It didn't say hello within 25 seconds.",
    );
    expect(verdict({ result: "install_failed", detail: "npm error 404\nmore", log_tail: [] }, "npm").detail).toBe(
      "Check the package name and your internet connection. npm error 404",
    );
  });

  it("words a web server, with or without its port, and offers to run it as one", () => {
    const found: PackageTestResult = { result: "looks_like_http", port: 3000, log_tail: [] };
    const web = verdict(found, "npm");
    expect(web.line).toBe("This one runs as a web server");
    expect(web.detail).toBe(
      "It started, but it opened a web address on port 3000 instead of talking to mcpwarp directly. mcpwarp can run it that way.",
    );
    expect(verdict({ result: "looks_like_http", port: null, log_tail: [] }, "npm").detail).toBe(
      "It started, but it opened a web address instead of talking to mcpwarp directly. mcpwarp can run it that way.",
    );
    expect(offersWebServer(found)).toBe(true);
    expect(offersWebServer({ result: "not_listening", port: 1, log_tail: [] })).toBe(false);
    expect(offersWebServer(null)).toBe(false);
  });

  it("says what went wrong as a web server, and where to fix it, without jargon", () => {
    const quiet = verdict({ result: "not_listening", port: 51234, log_tail: [] }, "npm");
    expect(quiet.line).toBe("Its web address never opened");
    expect(quiet.detail).toBe(
      "It started, but nothing answered on port 51234 within 25 seconds. If its instructions name a port, set it under More options and test again, or check its instructions (README) for what it needs.",
    );
    const lost = verdict({ result: "no_endpoint", port: 3000, tried: ["/mcp", "/"], log_tail: [] }, "npm");
    expect(lost.line).toBe("It started, but didn't answer like an MCP server");
    expect(lost.detail).toBe(
      "Something answers on port 3000, but not at /mcp or /. If its instructions give a different path, set it under More options and test again, or check its instructions (README).",
    );
    const taken = verdict({ result: "port_in_use", port: 3000 }, "npm");
    expect(taken.line).toBe("Port 3000 is taken");
    expect(taken.detail).toBe(
      "Another program on this computer is using port 3000, so mcpwarp didn't start it there. Close that program, or set another port under More options (or leave Port empty) and test again.",
    );
    expect(canAddAnyway({ result: "port_in_use", port: 3000 })).toBe(false);
    for (const v of [quiet, lost, taken, web()]) {
      expect(`${v.line} ${v.detail}`).not.toMatch(/stdio|HTTP|transport|PORT/);
    }
    function web() {
      return verdict({ result: "looks_like_http", port: 3000, log_tail: [] }, "npm");
    }
  });

  it("offers Add anyway only once it installed", () => {
    const exit = { code: 1, signal: null, uptime_ms: 5 };
    expect(canAddAnyway({ result: "exited", exit, log_tail: [] })).toBe(true);
    expect(canAddAnyway({ result: "timeout", phase: "hello", log_tail: [] })).toBe(true);
    expect(canAddAnyway({ result: "looks_like_http", port: null, log_tail: [] })).toBe(true);
    expect(canAddAnyway({ result: "timeout", phase: "install", log_tail: [] })).toBe(false);
    expect(canAddAnyway({ result: "install_failed", detail: "x", log_tail: [] })).toBe(false);
    expect(canAddAnyway({ result: "not_found", detail: "x" })).toBe(false);
    expect(canAddAnyway({ result: "cancelled" })).toBe(false);
    expect(canAddAnyway({ result: "not_mcp", detail: "x", log_tail: [] })).toBe(true);
    expect(canAddAnyway({ result: "timeout", phase: "listing", log_tail: [] })).toBe(true);
    expect(canAddAnyway({ result: "not_listening", port: 1, log_tail: [] })).toBe(true);
    expect(canAddAnyway({ result: "no_endpoint", port: 1, tried: [], log_tail: [] })).toBe(true);
    expect(canAddAnyway({ result: "choose_command", package: "x", version: "1.0.0", options: ["a", "b"] })).toBe(
      false,
    );
    expect(
      canAddAnyway({
        result: "ok",
        package: "x",
        version: "1.0.0",
        server_info: { name: null, version: null, protocol_version: null },
        tool_count: 1,
        tool_names: ["t"],
        transport: { mode: "stdio" },
      }),
    ).toBe(false);
  });

  it("marks the steps", () => {
    const at = (s: Partial<Parameters<typeof stepState>[1]>) =>
      [0, 1, 2, 3, 4].map((i) =>
        stepState(i, { running: false, adding: false, at: -1, ok: null, saveFailed: false, ...s }),
      );
    // Testing, at "Starting it".
    expect(at({ running: true, at: 2 })).toEqual(["done", "done", "active", "pending", "pending"]);
    // Failed while saying hello.
    expect(at({ at: 3, ok: false })).toEqual(["done", "done", "done", "failed", "pending"]);
    // Passed, now adding; then adding failed.
    expect(at({ at: 3, ok: true, adding: true })).toEqual(["done", "done", "done", "done", "active"]);
    expect(at({ at: 3, ok: true, saveFailed: true })).toEqual(["done", "done", "done", "done", "failed"]);
    // "Add anyway" after a failed hello: the failed step stays failed.
    expect(at({ at: 3, ok: false, adding: true })).toEqual(["done", "done", "done", "failed", "active"]);
  });
});

describe("suggestions", () => {
  it("asks only about a partly typed name", () => {
    expect(suggestText("  gith ")).toBe("gith");
    expect(suggestText("@modelcontextprotocol/serv")).toBe("@modelcontextprotocol/serv");
    expect(suggestText("g")).toBeNull();
    expect(suggestText("npx -y foo")).toBeNull();
    expect(suggestText('{"command":"npx"}')).toBeNull();
    expect(suggestText("foo@1.2")).toBeNull();
    expect(suggestText("foo==1.0")).toBeNull();
  });

  it("moves, wraps, picks and closes with the keyboard", () => {
    expect(listKey("ArrowDown", -1, 3)).toEqual({ active: 0, handled: true });
    expect(listKey("ArrowDown", 2, 3)).toEqual({ active: 0, handled: true });
    expect(listKey("ArrowUp", -1, 3)).toEqual({ active: 2, handled: true });
    expect(listKey("ArrowUp", 0, 3)).toEqual({ active: 2, handled: true });
    expect(listKey("ArrowUp", 2, 3)).toEqual({ active: 1, handled: true });
    expect(listKey("Enter", 1, 3)).toEqual({ active: 1, pick: 1, handled: true });
    // Nothing highlighted: Enter isn't the list's.
    expect(listKey("Enter", -1, 3)).toEqual({ active: -1, handled: false });
    // Esc closes the list and stops there, so the sheet stays open.
    expect(listKey("Escape", 1, 3)).toEqual({ active: -1, close: true, handled: true });
    expect(listKey("a", 1, 3)).toEqual({ active: 1, handled: false });
    expect(listKey("ArrowDown", -1, 0)).toEqual({ active: -1, handled: false });
  });
});
