import { describe, expect, it } from "vitest";
import type { RuntimeView, RuntimesStatus } from "./api";
import { commandHint, runtimesLine } from "./runtimes";

const node: RuntimeView = { present: true, version: "24.21.0", path: "/r/node/bin/node" };
const uv: RuntimeView = { present: true, version: "0.12.19", path: "/r/uv/uv" };
const gone: RuntimeView = { present: false, version: null, path: null };
const status = (n = node, u = uv, debug_build = false): RuntimesStatus => ({ node: n, uv: u, debug_build });

describe("runtimes line", () => {
  it("shows both versions when bundled", () => {
    expect(runtimesLine(status())).toBe("Node 24.21.0 · uv 0.12.19");
    expect(runtimesLine(null)).toBe("…");
  });

  it("says how to fix a missing runtime, per build", () => {
    expect(runtimesLine(status(gone, gone, true))).toBe("not bundled: run pnpm runtimes");
    expect(runtimesLine(status(gone, gone, false))).toBe("not bundled: reinstall mcpwarp");
    expect(runtimesLine(status(node, gone, false))).toBe("Node 24.21.0 · uv missing (reinstall mcpwarp)");
  });
});

describe("program name hint", () => {
  it("names only the tools that are bundled", () => {
    expect(commandHint(status(), "macos")).toBe(
      "node, npm, npx, uv, uvx and python use mcpwarp's built-in copies; other program names are looked up in the system folders (and Homebrew's on a Mac), not your shell's PATH.",
    );
    expect(commandHint(status(gone, uv), "macos")).toBe(
      "uv, uvx and python use mcpwarp's built-in copies; other program names are looked up in the system folders (and Homebrew's on a Mac), then your PATH.",
    );
    expect(commandHint(status(gone, gone), "macos")).toBe(
      "A program name is looked up in the system folders (and Homebrew's on a Mac), then your PATH.",
    );
    expect(commandHint(null, "macos")).toBe(commandHint(status(gone, gone), "macos"));
  });

  it("says Windows looks on the PATH too", () => {
    expect(commandHint(status(), "windows")).toContain(", then your PATH.");
    expect(commandHint(status(), "linux")).toContain(", not your shell's PATH.");
  });
});
