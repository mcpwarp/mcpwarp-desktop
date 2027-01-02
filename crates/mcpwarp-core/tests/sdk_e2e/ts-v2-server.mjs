// stdio server on @modelcontextprotocol/server 2.x via serveStdio.
// argv[2] = install dir; argv[3] = 'serve' (both eras, default) | 'reject' (2026 only).
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const pkg = process.argv[2];
const legacy = process.argv[3] ?? 'serve';
const load = p => import(pathToFileURL(join(pkg, 'node_modules', p)).href);
const { McpServer } = await load('@modelcontextprotocol/server/dist/index.mjs');
const { serveStdio } = await load('@modelcontextprotocol/server/dist/stdio.mjs');
const { z } = await load('zod/index.js');

let pokes = 0;
const factory = ({ era }) => {
    console.error(`e2e-ts-v2 factory era=${era}`);
    const server = new McpServer({ name: 'e2e-ts-v2', version: '2.0.0' }, { capabilities: { tools: { listChanged: true } } });
    server.registerTool('echo', { inputSchema: z.object({ text: z.string() }) }, async ({ text }) => ({
        content: [{ type: 'text', text }]
    }));
    server.registerTool('progress', { inputSchema: z.object({ steps: z.number() }) }, async ({ steps }, ctx) => {
        const token = ctx.mcpReq._meta?.progressToken;
        for (let i = 1; i <= steps; i++) {
            await new Promise(r => setTimeout(r, 100));
            if (token !== undefined) {
                await ctx.mcpReq.notify({
                    method: 'notifications/progress',
                    params: { progressToken: token, progress: i, total: steps }
                });
            }
        }
        return { content: [{ type: 'text', text: `done ${steps}` }] };
    });
    server.registerTool('poke', { inputSchema: z.object({}) }, async () => {
        pokes++;
        server.registerTool(`poked${pokes}`, { inputSchema: z.object({}) }, async () => ({ content: [] }));
        return { content: [{ type: 'text', text: `poked ${pokes}` }] };
    });
    server.registerTool('ask', { inputSchema: z.object({}) }, async (_, ctx) => {
        const answer = await ctx.mcpReq.requestSampling({
            messages: [{ role: 'user', content: { type: 'text', text: 'who?' } }],
            maxTokens: 10
        });
        return { content: [answer.content] };
    });
    return server;
};
serveStdio(factory, { legacy, onerror: e => console.error(`e2e-ts-v2 onerror: ${e.message}`) });
console.error(`e2e-ts-v2 ready legacy=${legacy}`);
