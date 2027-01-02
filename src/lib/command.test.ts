import { describe, expect, it } from "vitest";
import {
  batchFolder,
  changesWhatRuns,
  commandParts,
  envMap,
  envProblem,
  isSetup,
  maskLogins,
  placeholderProblem,
  programFill,
  quoteWord,
  readSetup,
  splitArgs,
  suggestCommandName,
  validEnvName,
  visible,
} from "./command";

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

  it("quotes a word so that it reads back the same", () => {
    for (const w of [
      "/Applications/My App.app/Contents/MacOS/x",
      "/Users/o'brien/s",
      `a "b" 'c'`,
      `"`,
      "",
      "C:\\Program Files\\X\\",
      "C:\\x\\mcp.bat",
    ]) {
      expect(splitArgs(quoteWord(w)), w).toEqual([w]);
    }
    expect(quoteWord("C:\\x\\mcp.bat")).toBe("C:\\x\\mcp.bat");
  });

  it("starts only a batch file in its own folder", () => {
    expect(batchFolder("C:\\Users\\Ann Lee\\Roblox\\mcp.BAT")).toBe("C:\\Users\\Ann Lee\\Roblox\\");
    expect(batchFolder("C:\\mcp.cmd")).toBe("C:\\");
    expect(batchFolder("C:\\x\\mcp.exe")).toBeNull();
    expect(batchFolder("/opt/x/server")).toBeNull();
  });

  it("finds a value that is still a placeholder", () => {
    for (const a of ["<KEY>", "--api-key=<YOUR_KEY>", "<a=b>", "${input:key}", "Bearer ${input:key}"]) {
      expect(placeholderProblem(["x", a], {})).toBe(`Replace “${a}” with your own value.`);
    }
    for (const a of ["your-api-key", "your_notes.txt", "a<b", "--x=1", "<>", "<a>x</a>", "${HOME}"]) {
      expect(placeholderProblem([a], { A: a }), a).toBeNull();
    }
    expect(placeholderProblem([], { MODE: "x", TOKEN: "s3cret ${input:key}" })).toBe(
      "Replace “${input:key}” in TOKEN with your own value.",
    );
  });

  it("shows hidden characters as codes", () => {
    expect(visible("/Users/Zoë/a b")).toBe("/Users/Zoë/a b");
    expect(visible("a\u202eb\u200bc\u00a0d\ne\u2800f")).toBe("a[U+202E]b[U+200B]c[U+00A0]d[U+000A]e[U+2800]f");
  });

  it("knows the settings that change what runs", () => {
    const open =
      "PATH Path NODE_OPTIONS PYTHONPATH LD_PRELOAD LD_LIBRARY_PATH LD_AUDIT DYLD_INSERT_LIBRARIES npm_config_registry " +
      "NPM_CONFIG_REGISTRY UV_INDEX UV_INDEX_URL UV_DEFAULT_INDEX UV_EXTRA_INDEX_URL PIP_INDEX_URL PIP_EXTRA_INDEX_URL";
    for (const n of open.split(" ")) expect(changesWhatRuns(n), n).toBe(true);
    const secret =
      "GITHUB_TOKEN MY_PATH PATH_TOKEN OLD_KEY LD_SDK_KEY LD_ACCESS_TOKEN NPM_CONFIG__AUTH UV_INDEX_X_PASSWORD UV_PUBLISH_TOKEN";
    for (const n of secret.split(" ")) expect(changesWhatRuns(n), n).toBe(false);
  });

  it("hides logins in URLs, never the host", () => {
    expect(maskLogins("https://u:p@ss@pypi.corp/simple corp=https://tok@b.io/x")).toBe(
      "https://••••@pypi.corp/simple corp=https://••••@b.io/x",
    );
    for (const u of ["https://x.io/simple", "https://evil.io/@npmjs.org/", "https://evil.io\\@npmjs.org", "https://evil.io?@npmjs.org"]) {
      expect(maskLogins(u)).toBe(u);
    }
  });
});

describe("pasted setup", () => {
  const fills = (setup: unknown) => {
    const r = readSetup(JSON.stringify(setup));
    return "servers" in r ? r.servers.map(programFill) : r.error;
  };

  it("fills in the program, arguments, settings and folder", () => {
    const server = {
      command: "/opt/my tools/server",
      args: ["--port", 3000, "a b"],
      env: { TOKEN: "<YOUR_TOKEN>", MODE: "fast" },
      cwd: "/opt/my tools",
    };
    const filled = {
      command: '"/opt/my tools/server"',
      argsText: "--port\n3000\na b",
      rows: [
        { name: "TOKEN", value: "" },
        { name: "MODE", value: "fast" },
      ],
      cwd: "/opt/my tools",
    };
    expect(fills({ mcpServers: { mine: server } })).toEqual([{ ...filled, name: "mine" }]);
    expect(fills({ servers: { mine: server } })).toEqual([{ ...filled, name: "mine" }]);
    expect(fills({ mine: server })).toEqual([{ ...filled, name: "mine" }]);
    expect(fills(server)).toEqual([{ ...filled, name: null }]);
  });

  it("lists several servers in order, without those that run no program", () => {
    const r = readSetup(
      JSON.stringify({ mcpServers: { b: { command: "x" }, web: { url: "https://x" }, a: { command: "y" } } }),
    );
    expect("servers" in r && r.servers.map((s) => s.name)).toEqual(["b", "a"]);
  });

  it("reads setups the way people copy them", () => {
    const server = `{"command": "/opt/s", "args": ["https://x.io/a", "/* b */", "c,]"]}`;
    const loose = `{"command": "/opt/s", // it's "here"
      /* and, } */ "args": ["https://x.io/a", "/* b */", "c,]",],}`;
    for (const text of [
      "```json\n" + `{"mcpServers": {"roblox": ${server}}}` + "\n```",
      "Note: \"Install it first:\"\n```bash\nnpm i x\n```\nAdd this to your config:\n\n" +
        '```json title=".vscode/mcp.json" {1}\n' + `{"mcpServers": {"roblox": ${server}}}` + "\n```\nThen restart.",
      "```json " + `{"roblox": ${server}}` + "```",
      "```{\n" + `"roblox": ${server}}` + "\n```",
      `"roblox": ${server}`,
      `"roblox": ${loose},`,
      "```\n" + `"roblox": ${server}, // last` + "\n```\n",
      `"mcpServers": {"roblox": ${server}}`,
      `{"editor.tabSize": 2, "mcp": {"servers": {"roblox": ${server}}}}`,
      `// settings.json\n{"mcpServers": {"roblox": ${loose}}}`,
    ]) {
      expect(isSetup(text), text).toBe(true);
      const r = readSetup(text);
      expect("servers" in r && r.servers.map(programFill), text).toEqual([
        { command: "/opt/s", argsText: "https://x.io/a\n/* b */\nc,]", rows: [], cwd: "", name: "roblox" },
      ]);
    }
    expect(fills({ command: "x" })).toEqual([expect.objectContaining({ command: "x", name: null })]);
  });

  it("never takes a setup for a command, nor a command for a setup", () => {
    for (const text of ['"roblox": {', "roblox: {", "“roblox”: {", "'a': {'command': 'x'}", "[1]", "}", '"command": "x",']) {
      expect(isSetup(text), text).toBe(true);
    }
    for (const text of [
      '"/opt/my tools/s" --url http://x:1',
      '"C:\\Program Files\\x.exe" --a "b: c"',
      "C:\\x\\mcp.bat",
      "C:/x/mcp.exe",
      "npx -y x",
      "cmd /c \"cd /d %LOCALAPPDATA%\\Roblox && .\\mcp.bat\"",
      "//host/share/s.exe",
      "",
    ]) {
      expect(isSetup(text), text).toBe(false);
    }
  });

  it("reads both Roblox setups", () => {
    const parts = (command: string, args: string[]) => {
      const [f] = fills({ mcpServers: { Roblox_Studio: { command, args } } }) as { command: string; argsText: string }[];
      return commandParts(f.command, f.argsText);
    };
    const bat = ["/c", "%LOCALAPPDATA%\\Roblox\\mcp.bat"];
    expect(parts("cmd.exe", bat)).toEqual({ command: "cmd.exe", args: bat });
    const cd = ["/c", "cd /d %LOCALAPPDATA%\\Roblox && .\\mcp.bat"];
    expect(parts("cmd.exe", cd)).toEqual({ command: "cmd.exe", args: cd });
  });

  it("says what it can't use", () => {
    expect(readSetup("{ nope")).toEqual({ error: expect.stringContaining("couldn't read that setup") });
    expect(fills({ mcpServers: { web: { url: "https://x" } } })).toContain("doesn't start a program");
    for (const a of ["", "a\nb", " a"]) {
      expect(fills({ command: "x", args: [a] })).toEqual([{ error: expect.stringContaining("One of the arguments") }]);
    }
    expect(fills({ command: "x", args: [{}] })).toEqual([{ error: expect.stringContaining("couldn't read") }]);
    expect(fills({ command: "x", env: { A: [1] } })).toEqual([{ error: expect.stringContaining("couldn't read") }]);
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
    expect(suggestCommandName("C:\\Roblox\\studio.bat", [])).toBe("studio");
    expect(suggestCommandName("/opt/服务器", [])).toBe("server");
    expect(suggestCommandName("", [])).toBe("");
  });
});
