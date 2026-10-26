export const DOCS_URL = "https://mcpwarp.io/docs/";

// Step-by-step guides on the mcpwarp site, one per client.

export const CONNECT_GUIDES = {
  claude: "https://mcpwarp.io/docs/how-to/connect-claude/",
  chatgpt: "https://mcpwarp.io/docs/how-to/connect-chatgpt/",
  other: "https://mcpwarp.io/docs/how-to/connect-other-clients/",
} as const;

export type ConnectClient = keyof typeof CONNECT_GUIDES;
