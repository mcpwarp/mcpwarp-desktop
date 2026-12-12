// Legacy (2025) stdio server on @modelcontextprotocol/sdk 1.x. argv[2] = install dir.
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const pkg = process.argv[2];
const load = p => import(pathToFileURL(join(pkg, 'node_modules', p)).href);
const base = '@modelcontextprotocol/sdk/dist/esm';
const { McpServer } = await load(`${base}/server/mcp.js`);
const { StdioServerTransport } = await load(`${base}/server/stdio.js`);
const { z } = await load('zod/index.js');

const server = new McpServer({ name: 'e2e-ts-v1', version: '1.0.0' });
server.registerTool('echo', { inputSchema: { text: z.string() } }, async ({ text }) => ({
    content: [{ type: 'text', text }]
}));
server.registerTool('progress', { inputSchema: { steps: z.number() } }, async ({ steps }, extra) => {
    const token = extra._meta?.progressToken;
    for (let i = 1; i <= steps; i++) {
        await new Promise(r => setTimeout(r, 100));
        if (token !== undefined) {
            await extra.sendNotification({
                method: 'notifications/progress',
                params: { progressToken: token, progress: i, total: steps }
            });
        }
    }
    return { content: [{ type: 'text', text: `done ${steps}` }] };
});
await server.connect(new StdioServerTransport());
console.error('e2e-ts-v1 ready');
