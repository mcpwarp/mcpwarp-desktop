import { describe, expect, it } from "vitest";
import { fieldsOf, fieldsProblem, pathProblem, portProblem, sameTransport, toTransport } from "./transport";

describe("web server fields", () => {
  it("round-trips a transport through the fields", () => {
    expect(fieldsOf(undefined)).toEqual({ mode: "stdio", port: "", path: "" });
    expect(fieldsOf({ mode: "http", port: 3000 })).toEqual({ mode: "http", port: "3000", path: "" });
    expect(toTransport({ mode: "http", port: " 8080 ", path: " /api/mcp " })).toEqual({
      mode: "http",
      port: 8080,
      path: "/api/mcp",
    });
    // Empty fields mean "mcpwarp finds it": left out.
    expect(toTransport({ mode: "http", port: "", path: "  " })).toEqual({ mode: "http" });
    // Port and path don't count while it runs directly.
    expect(toTransport({ mode: "stdio", port: "3000", path: "/x" })).toEqual({ mode: "stdio" });
  });

  it("checks the port and the path like Rust does", () => {
    for (const ok of ["", "1", "3000", "65535"]) expect(portProblem(ok)).toBeNull();
    for (const bad of ["0", "65536", "30a", "-1", "3000.5"]) {
      expect(portProblem(bad)).toBe("Use a port number from 1 to 65535.");
    }
    for (const ok of ["", "/", "/mcp", "/api/v1/mcp?x=1"]) expect(pathProblem(ok)).toBeNull();
    for (const bad of ["mcp", "/a b", "/x#y"]) {
      expect(pathProblem(bad)).toBe("Start the path with / and leave out spaces, like /mcp.");
    }
    expect(fieldsProblem({ mode: "stdio", port: "0", path: "x" })).toBeNull();
    expect(fieldsProblem({ mode: "http", port: "0", path: "" })).toContain("port");
  });

  it("tells a change from none", () => {
    expect(sameTransport(undefined, { mode: "stdio" })).toBe(true);
    expect(sameTransport({ mode: "http" }, { mode: "http", path: undefined })).toBe(true);
    expect(sameTransport({ mode: "http" }, { mode: "http", port: 3000 })).toBe(false);
    expect(sameTransport(undefined, { mode: "http" })).toBe(false);
  });
});
