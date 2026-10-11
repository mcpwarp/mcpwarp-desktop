import { describe, expect, it } from "vitest";
import { chooseUrl, replyText, type Found } from "./addserver";
import { normalizeLocalUrl } from "./normalize";

function choose(input: string, pathEdited = false, pathField = "", found: Found | null = null) {
  const c = chooseUrl(normalizeLocalUrl(input), pathEdited, pathField, found);
  if (!c) throw new Error(`no choice for ${input}`);
  return c;
}

describe("chooseUrl", () => {
  it("is null without a usable address", () => {
    expect(chooseUrl(null, false, "", null)).toBeNull();
    expect(chooseUrl(normalizeLocalUrl("https://x"), false, "", null)).toBeNull();
  });

  it("discovers when no path is typed, showing /mcp until found", () => {
    const c = choose("3141");
    expect(c).toMatchObject({ mode: "discover", probeUrl: "http://127.0.0.1:3141/mcp" });
    expect(c.saveUrl).toBe("http://127.0.0.1:3141/mcp");
  });

  it("saves what discovery found for this address only", () => {
    const found = { base: "http://127.0.0.1:3141/mcp", url: "http://127.0.0.1:3141/" };
    const root = { mode: "discover", saveUrl: "http://127.0.0.1:3141/", forwardUrl: "http://127.0.0.1:3141/" };
    expect(choose("3141", false, "", found)).toMatchObject(root);
    expect(choose("31411", false, "", found)).toMatchObject({
      mode: "discover",
      saveUrl: "http://127.0.0.1:31411/mcp",
      forwardUrl: "http://127.0.0.1:31411/mcp",
    });
    // Back to the address it was found for, or a Path field edited then cleared.
    expect(choose("3141", false, "", found)).toMatchObject(root);
    expect(choose("3141", true, "/x", found)).toMatchObject({
      mode: "explicit",
      saveUrl: "http://127.0.0.1:3141/x",
    });
    expect(choose("3141", false, "", found)).toMatchObject(root);
  });

  it("takes a typed path literally and ignores discovery", () => {
    const found = { base: "http://127.0.0.1:3141/", url: "http://127.0.0.1:3141/mcp" };
    const c = choose("3141/", false, "", found);
    expect(c).toMatchObject({ mode: "explicit", saveUrl: "http://127.0.0.1:3141/" });
  });

  it("follows an edited Path field", () => {
    const found = { base: "http://127.0.0.1:3141/mcp", url: "http://127.0.0.1:3141/" };
    const c = choose("3141", true, "/api/mcp", found);
    expect(c).toMatchObject({ mode: "explicit", saveUrl: "http://127.0.0.1:3141/api/mcp" });
    expect(choose("localhost:3141/x", true, "y").saveUrl).toBe("http://localhost:3141/y");
  });
});

describe("replyText", () => {
  it("says it plainly", () => {
    expect(replyText(404)).toContain("no such page");
    expect(replyText(200)).toContain("other than MCP");
    expect(replyText(500)).toContain("500");
    for (const s of [404, 200, 500]) expect(replyText(s)).not.toMatch(/HTTP/);
  });
});
