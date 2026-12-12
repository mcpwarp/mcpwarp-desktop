// Which local URL the "Running on my computer" sheet shows, probes and saves.

import { type Normalized, withPath } from "./normalize";

/** `discover`: no path typed or set, so look at /mcp, then /. */
export type UrlMode = "discover" | "explicit";

export interface UrlChoice {
  mode: UrlMode;
  /** What Test connection probes; in discover mode, the /mcp default. */
  probeUrl: string;
  /** The "mcpwarp will forward to …" line. */
  forwardUrl: string;
  /** What Add server saves. */
  saveUrl: string;
}

/** Where discovery found the server for the address `base`. */
export interface Found {
  base: string;
  url: string;
}

export function chooseUrl(
  norm: Normalized | null,
  pathEdited: boolean,
  pathField: string,
  found: Found | null,
): UrlChoice | null {
  if (!norm?.ok) return null;
  const mode: UrlMode = !norm.pathExplicit && !pathEdited ? "discover" : "explicit";
  const probeUrl = pathEdited ? withPath(norm.url, pathField) : norm.url;
  const saveUrl = mode === "discover" && found?.base === probeUrl ? found.url : probeUrl;
  return { mode, probeUrl, forwardUrl: saveUrl, saveUrl };
}

/** A non-MCP reply in plain words. */
export function replyText(status: number): string {
  if (status === 404) return "The server said it has no such page (404).";
  if (status >= 200 && status < 300) return "The server answered, but with something other than MCP.";
  return `The server turned the request down (code ${status}).`;
}
