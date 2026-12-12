import { describe, expect, it } from "vitest";
import {
  normalizeLocalUrl,
  shortLocal,
  slugify,
  suggestName,
  validateName,
  withPath,
} from "./normalize";
// Shared with src-tauri/src/normalize.rs, so both sides agree.
import cases from "../../tests/fixtures/normalize.json";

function url(input: string): string {
  const r = normalizeLocalUrl(input);
  if (!r.ok) throw new Error(r.error);
  return r.url;
}

describe("normalizeLocalUrl", () => {
  it("matches the shared fixture", () => {
    expect(cases.length).toBeGreaterThan(20);
    for (const c of cases as {
      input: string;
      url?: string;
      path_explicit?: boolean;
      error?: string;
    }[]) {
      const r = normalizeLocalUrl(c.input);
      if (c.url !== undefined) {
        expect(c.path_explicit, `input ${JSON.stringify(c.input)}`).toBeTypeOf("boolean");
        expect(r, `input ${JSON.stringify(c.input)}`).toMatchObject({
          ok: true,
          url: c.url,
          pathExplicit: c.path_explicit,
        });
      } else if (c.error !== undefined) {
        expect(r.ok, `input ${JSON.stringify(c.input)}`).toBe(false);
        expect(!r.ok && r.error, `input ${JSON.stringify(c.input)}`).toContain(c.error);
      } else {
        expect.fail(`fixture case ${JSON.stringify(c.input)} has neither url nor error`);
      }
    }
  });

  it("turns a port into a loopback URL", () => {
    expect(url("3000")).toBe("http://127.0.0.1:3000/mcp");
    expect(url(" :8080 ")).toBe("http://127.0.0.1:8080/mcp");
    const r = normalizeLocalUrl("3000");
    expect(r.ok && r.note).toBeTruthy();
  });

  it("rejects out-of-range ports", () => {
    for (const p of ["0", "65536", "99999999999"]) {
      expect(normalizeLocalUrl(p).ok).toBe(false);
    }
  });

  it("fills in scheme and path", () => {
    expect(url("localhost:3000")).toBe("http://localhost:3000/mcp");
    expect(url("http://127.0.0.1:3000")).toBe("http://127.0.0.1:3000/mcp");
    expect(url("http://[::1]:3000")).toBe("http://[::1]:3000/mcp");
    const r = normalizeLocalUrl("http://localhost:3000");
    expect(r.ok && r.note).toContain("/mcp");
    expect(r.ok && r.pathExplicit).toBe(false);
  });

  it("takes a typed path literally, even just /", () => {
    expect(url("3141/")).toBe("http://127.0.0.1:3141/");
    expect(url("3141/foo")).toBe("http://127.0.0.1:3141/foo");
    expect(url("http://127.0.0.1:3000/")).toBe("http://127.0.0.1:3000/");
    const r = normalizeLocalUrl("3141/");
    expect(r.ok && r.pathExplicit).toBe(true);
  });

  it("swaps the path of a URL", () => {
    expect(withPath("http://127.0.0.1:3141/mcp", "/")).toBe("http://127.0.0.1:3141/");
    expect(withPath("http://127.0.0.1:3141/mcp", "")).toBe("http://127.0.0.1:3141/");
    expect(withPath("http://127.0.0.1:3141/mcp", "api/mcp")).toBe("http://127.0.0.1:3141/api/mcp");
    expect(withPath("http://box.lan/x?y=1", "/z")).toBe("http://box.lan/z?y=1");
  });

  it("keeps an explicit path and query", () => {
    expect(url("http://localhost:9000/api/mcp")).toBe("http://localhost:9000/api/mcp");
    expect(url("http://box.lan/x?y=1")).toBe("http://box.lan/x?y=1");
    const r = normalizeLocalUrl("http://localhost:9000/api/mcp");
    expect(r.ok && r.note).toBeNull();
  });

  it("rejects what cannot work", () => {
    expect(normalizeLocalUrl("").ok).toBe(false);
    expect(normalizeLocalUrl("   ").ok).toBe(false);
    const https = normalizeLocalUrl("https://localhost:3000");
    expect(!https.ok && https.error).toContain("http://");
    expect(normalizeLocalUrl("ftp://localhost").ok).toBe(false);
    expect(normalizeLocalUrl("http://").ok).toBe(false);
    expect(normalizeLocalUrl("not a url at all").ok).toBe(false);
  });
});

describe("names", () => {
  it("slugifies within the rule", () => {
    expect(slugify("My Box.lan")).toBe("my-box-lan");
    expect(slugify("--a__b--")).toBe("a-b");
    const long = slugify("a".repeat(29) + "-bcdef");
    expect(long.length).toBeLessThanOrEqual(30);
    expect(long.endsWith("-")).toBe(false);
    expect(validateName(long)).toBeNull();
  });

  it("suggests from host and port", () => {
    expect(suggestName("http://127.0.0.1:3000/mcp")).toBe("local-3000");
    expect(suggestName("http://localhost:8080/mcp")).toBe("local-8080");
    expect(suggestName("http://my-box.lan:8080/mcp")).toBe("my-box-8080");
    expect(suggestName("http://studio/mcp")).toBe("studio-80");
    expect(suggestName("nonsense")).toBe("");
  });

  it("validates like the tunnel does", () => {
    expect(validateName("echo")).toBeNull();
    expect(validateName("a")).toBeNull();
    expect(validateName("my-server-2")).toBeNull();
    expect(validateName("")).toMatch(/name/);
    expect(validateName("Echo")).toMatch(/lowercase/);
    expect(validateName("my server")).toMatch(/spaces/);
    expect(validateName("my_server")).toMatch(/letters, numbers and hyphens/);
    expect(validateName("-echo")).toMatch(/Start and end/);
    expect(validateName("echo-")).toMatch(/Start and end/);
    expect(validateName("a".repeat(31))).toMatch(/30/);
    expect(validateName("a".repeat(30))).toBeNull();
    expect(validateName("echo", ["echo"])).toMatch(/already/);
  });

  it("shortens local URLs for display", () => {
    expect(shortLocal("http://127.0.0.1:3000/mcp")).toBe("127.0.0.1:3000/mcp");
  });
});
