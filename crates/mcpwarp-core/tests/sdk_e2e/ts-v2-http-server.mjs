// The SDK's own HTTP server, to probe directly. argv[2] = install dir;
// argv[3] = 'stateless' (default) | 'reject'. Prints its port on stdout.
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import http from 'node:http';

const [pkg, legacy = 'stateless'] = process.argv.slice(2);
const load = p => import(pathToFileURL(join(pkg, 'node_modules', p)).href);
const { McpServer, createMcpHandler } = await load('@modelcontextprotocol/server/dist/index.mjs');
const { toNodeHandler, localhostHostValidation } = await load('@modelcontextprotocol/node/dist/index.mjs');
const { z } = await load('zod/index.js');

const factory = () => {
    const server = new McpServer({ name: 'e2e-ts-v2-http', version: '2.0.0' });
    server.registerTool('echo', { inputSchema: z.object({ text: z.string() }) }, async ({ text }) => ({
        content: [{ type: 'text', text }]
    }));
    return server;
};
const handler = toNodeHandler(createMcpHandler(factory, { legacy }));
const validateHost = localhostHostValidation();
http.createServer((req, res) => {
    if (!validateHost(req, res)) return;
    if (!req.url.startsWith('/mcp')) {
        res.writeHead(404).end();
        return;
    }
    handler(req, res);
}).listen(0, '127.0.0.1', function () {
    console.log(this.address().port);
});
setTimeout(() => process.exit(0), 60_000);
