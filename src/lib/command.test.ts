import { describe, expect, it } from "vitest";
import { commandParts, envMap, envProblem, splitArgs, suggestCommandName, validEnvName } from "./command";

describe("command line", () => {
  it("splits on spaces and keeps quotes together", () => {
    expect(splitArgs(`npx -y "my server"  'a b' x`)).toEqual(["npx", "-y", "my server", "a b", "x"]);
    expect(splitArgs(`node ""`)).toEqual(["node", ""]);
    expect(splitArgs("   ")).toEqual([]);
  });

  it("takes a whole line in Command and one argument per line below", () => {
    expect(commandParts("npx -y @modelcontextprotocol/server-everything", "")).toEqual({
      command: "npx",
      args: ["-y", "@modelcontextprotocol/server-everything"],
    });
    expect(commandParts(" /usr/local/bin/my-server ", "--port\n\n  8080 \n")).toEqual({
      command: "/usr/local/bin/my-server",
      args: ["--port", "8080"],
    });
  });
});

describe("settings", () => {
  it("checks names", () => {
    expect(validEnvName("GITHUB_TOKEN")).toBe(true);
    expect(validEnvName("_x1")).toBe(true);
    expect(validEnvName("1X")).toBe(false);
    expect(validEnvName("A-B")).toBe(false);
    expect(envProblem([{ name: "", value: "" }])).toBeNull();
    expect(envProblem([{ name: "", value: "v" }])).toBe("Every setting needs a name.");
    expect(envProblem([{ name: "A-B", value: "" }])).toContain("A-B");
    expect(envProblem([{ name: "A", value: "1" }, { name: " A", value: "2" }])).toContain("twice");
  });

  it("builds the map, skipping blank rows", () => {
    expect(
      envMap([
        { name: " TOKEN ", value: "s3cret" },
        { name: "", value: "" },
      ]),
    ).toEqual({ TOKEN: "s3cret" });
  });
});

describe("suggestCommandName", () => {
  it("names it after the package or the program", () => {
    expect(suggestCommandName("npx", ["-y", "@modelcontextprotocol/server-everything"])).toBe("everything");
    expect(suggestCommandName("uvx", ["mcp-server-fetch"])).toBe("fetch");
    expect(suggestCommandName("npx", ["-y", "github-mcp@1.2.3"])).toBe("github");
    expect(suggestCommandName("/opt/tools/My_Server.py", [])).toBe("my-server");
    expect(suggestCommandName("", [])).toBe("");
  });
});
