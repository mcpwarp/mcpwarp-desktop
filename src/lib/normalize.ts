// What a user types for "Running on my computer" → a local MCP URL, a
// suggested name, and the name rule. Mirrors src-tauri/src/normalize.rs and
// mcpwarp-core's config::validate_name.

export const DEFAULT_MCP_PATH = "/mcp";
export const MAX_NAME_LEN = 30;

export type Normalized =
  | {
      ok: true;
      url: string;
      /**
       * The input named a path (even just `/`). Without one, `url` carries
       * DEFAULT_MCP_PATH and the real path is worth discovering.
       */
      pathExplicit: boolean;
      /** Plain-English note about what was filled in, if anything. */
      note: string | null;
    }
  | { ok: false; error: string };

const LOOPBACK = new Set(["localhost", "127.0.0.1", "[::1]", "0.0.0.0"]);
const PORT_RANGE = "Port numbers go from 1 to 65535.";
const NOT_AN_ADDRESS = "That doesn't look like a web address or a port number.";
const PORT_ALONE = "A port on its own means this computer.";
const LOOKS_AT = `mcpwarp looks for the server at ${DEFAULT_MCP_PATH}, then at /.`;

export function normalizeLocalUrl(input: string): Normalized {
  const s = input.trim();
  if (!s) return { ok: false, error: "Enter a port number or an address." };

  const portForm = /^:?(\d+)([/?#].*)?$/s.exec(s);
  if (portForm) {
    const port = Number(portForm[1]);
    if (port < 1 || port > 65535) return { ok: false, error: PORT_RANGE };
    const tail = portForm[2] ?? "";
    const explicit = tail.startsWith("/");
    let url: URL;
    try {
      url = new URL(`http://127.0.0.1:${port}${explicit ? "" : DEFAULT_MCP_PATH}${tail}`);
    } catch {
      return { ok: false, error: NOT_AN_ADDRESS };
    }
    tidy(url);
    return explicit
      ? { ok: true, url: url.href, pathExplicit: true, note: PORT_ALONE }
      : { ok: true, url: url.href, pathExplicit: false, note: `${PORT_ALONE} ${LOOKS_AT}` };
  }

  // `http:/localhost:3000`: a scheme with one slash is a typo.
  if (/^[A-Za-z][A-Za-z0-9+.-]*:\/(?!\/)/.test(s)) return { ok: false, error: NOT_AN_ADDRESS };
  const schemeEnd = s.indexOf("://");
  const rest = schemeEnd >= 0 ? s.slice(schemeEnd + 3) : s;
  const authorityEnd = /[/\\?#]/.exec(rest);
  const pathExplicit = authorityEnd !== null && (authorityEnd[0] === "/" || authorityEnd[0] === "\\");
  const authority = authorityEnd ? rest.slice(0, authorityEnd.index) : rest;
  const host = authority.startsWith("[") ? authority : authority.split(":")[0];
  // No user names or passwords, and no host that the URL parser would turn
  // into an IPv4 address (`3141:80` → 0.0.12.69, `１２３` → 0.0.0.123).
  if (authority.includes("@") || !/^[\x00-\x7f]*$/.test(host) || /^[0-9]+$/.test(host)) {
    return { ok: false, error: NOT_AN_ADDRESS };
  }
  let url: URL;
  try {
    url = new URL(schemeEnd >= 0 ? s : `http://${s}`);
  } catch {
    return { ok: false, error: NOT_AN_ADDRESS };
  }
  if (url.protocol === "https:") {
    return {
      ok: false,
      error: "Use an http:// address. Servers on your computer don't need https.",
    };
  }
  if (url.protocol !== "http:") {
    return {
      ok: false,
      error: `Only http:// addresses work here, not ${url.protocol.replace(":", "")}://.`,
    };
  }
  if (!url.hostname) return { ok: false, error: "The address needs a host, like localhost." };
  if (url.port === "0") return { ok: false, error: PORT_RANGE };

  let note: string | null = null;
  if (!pathExplicit && (url.pathname === "" || url.pathname === "/")) {
    url.pathname = DEFAULT_MCP_PATH;
    note = `No path given, so ${LOOKS_AT}`;
  }
  tidy(url);
  return { ok: true, url: url.href, pathExplicit, note };
}

/** Drops a fragment and an empty `?`: neither reaches the server. */
function tidy(url: URL): void {
  url.hash = "";
  if (url.search === "") url.search = "";
}

/** `url` with its path replaced by `path` (a leading `/` is added if missing). */
export function withPath(url: string, path: string): string {
  const u = new URL(url);
  const p = path.trim();
  u.pathname = p.startsWith("/") ? p : `/${p}`;
  return u.href;
}

/** Lowercase, hyphen-separated, within the name rule. */
export function slugify(s: string): string {
  let out = s
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
  if (out.length > MAX_NAME_LEN) out = out.slice(0, MAX_NAME_LEN).replace(/-+$/, "");
  return out;
}

/** A name for a local URL: `local-3000`, or `my-box-8080` for other hosts. */
export function suggestName(localUrl: string): string {
  let url: URL;
  try {
    url = new URL(localUrl);
  } catch {
    return "";
  }
  const port = url.port || (url.protocol === "http:" ? "80" : "");
  const host = url.hostname;
  const base = LOOPBACK.has(host) ? "local" : (host.split(".")[0] ?? host);
  return slugify(port ? `${base}-${port}` : base);
}

/** `null` when valid, else a plain-English reason. */
export function validateName(name: string, existing: readonly string[] = []): string | null {
  if (name.length === 0) return "Give it a name.";
  if (name.length > MAX_NAME_LEN) return `Keep it to ${MAX_NAME_LEN} characters or fewer.`;
  if (/[A-Z]/.test(name)) return "Use lowercase letters only.";
  if (/\s/.test(name)) return "Use hyphens instead of spaces.";
  if (!/^[a-z0-9-]+$/.test(name)) return "Use only lowercase letters, numbers and hyphens.";
  if (name.startsWith("-") || name.endsWith("-")) return "Start and end with a letter or number.";
  if (existing.includes(name)) return "You already have a server with this name.";
  return null;
}

/** `http://127.0.0.1:3000/mcp` → `127.0.0.1:3000/mcp`, for display. */
export function shortLocal(url: string): string {
  return url.replace(/^https?:\/\//, "");
}
