// usage: node ts-client.mjs v1|v2 INSTALL_DIR URL [legacy|auto|2026-07-28] [--listen] [--ask]
// --ask (v1 only): offers sampling and calls the tool that asks for it.
// Prints one JSON line per HTTP exchange and per step; exit code 1 on error.
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const [gen, pkg, url, mode = 'legacy', ...rest] = process.argv.slice(2);
const listen = rest.includes('--listen');
const ask = rest.includes('--ask');
const t0 = Date.now();
const log = o => console.log(JSON.stringify({ t: Date.now() - t0, ...o }));
const load = p => import(pathToFileURL(join(pkg, 'node_modules', p)).href);

const loggingFetch = async (input, init = {}) => {
    const h = new Headers(init.headers);
    let rpc;
    try {
        rpc = init.body ? JSON.parse(init.body) : undefined;
    } catch {}
    const started = Date.now();
    const res = await fetch(input, init);
    const entry = {
        kind: 'http',
        verb: init.method ?? 'GET',
        rpc: rpc?.method ?? (rpc?.result ? 'response' : undefined),
        mcpMethod: h.get('mcp-method'),
        mcpName: h.get('mcp-name'),
        protoHdr: h.get('mcp-protocol-version'),
        session: h.get('mcp-session-id') ? 'yes' : 'no',
        status: res.status,
        ctype: res.headers.get('content-type'),
        headMs: Date.now() - started
    };
    if (res.status >= 400) entry.body = (await res.clone().text()).slice(0, 600);
    log(entry);
    return res;
};

let Client, Transport;
if (gen === 'v1') {
    const base = '@modelcontextprotocol/sdk/dist/esm';
    ({ Client } = await load(`${base}/client/index.js`));
    ({ StreamableHTTPClientTransport: Transport } = await load(`${base}/client/streamableHttp.js`));
} else {
    ({ Client, StreamableHTTPClientTransport: Transport } = await load('@modelcontextprotocol/client/dist/index.mjs'));
}
const opts =
    gen === 'v2' && mode !== 'legacy' ? { versionNegotiation: { mode: mode === 'auto' ? 'auto' : { pin: mode } } } : {};
if (ask) opts.capabilities = { sampling: {} };
const client = new Client({ name: `e2e-client-${gen}`, version: '1.0.0' }, opts);
if (ask) {
    const { CreateMessageRequestSchema } = await load('@modelcontextprotocol/sdk/dist/esm/types.js');
    client.setRequestHandler(CreateMessageRequestSchema, async () => ({
        model: 'e2e',
        role: 'assistant',
        content: { type: 'text', text: 'e2e-client-v1' }
    }));
}
const transport = new Transport(new URL(url), { fetch: loggingFetch });
const timeout = setTimeout(() => {
    log({ kind: 'fatal', error: 'overall timeout' });
    process.exit(3);
}, 60_000);
try {
    await client.connect(transport);
    log({
        kind: 'connected',
        protocolVersion: transport.protocolVersion ?? client.getNegotiatedProtocolVersion?.(),
        server: client.getServerVersion?.()
    });
    const tools = await client.listTools();
    log({ kind: 'tools', names: tools.tools.map(t => t.name) });
    const progress = [];
    const onprogress = p => {
        progress.push(p.progress);
        log({ kind: 'progress', p });
    };
    const params = { name: 'progress', arguments: { steps: 3 } };
    // v1: callTool(params, resultSchema, options); v2: callTool(params, options).
    const r =
        gen === 'v1'
            ? await client.callTool(params, undefined, { onprogress })
            : await client.callTool(params, { onprogress });
    log({ kind: 'call', text: r.content?.[0]?.text, progressCount: progress.length });
    if (ask) {
        const answer = await client.callTool({ name: 'ask', arguments: {} });
        log({ kind: 'asked', text: answer.content?.[0]?.text });
    }
    if (listen) {
        client.setNotificationHandler('notifications/tools/list_changed', n => log({ kind: 'listChanged', n }));
        const sub = await client.listen({ toolsListChanged: true });
        log({ kind: 'listenOpen', honored: sub.honoredFilter });
        await client.callTool({ name: 'poke', arguments: {} });
        await new Promise(r => setTimeout(r, 1000));
        await sub.close();
        log({ kind: 'listenClosed', how: await sub.closed });
    }
    await client.close();
    log({ kind: 'done' });
} catch (e) {
    log({ kind: 'error', name: e?.name, code: e?.code, message: String(e?.message ?? e).slice(0, 600) });
    process.exitCode = 1;
} finally {
    clearTimeout(timeout);
}
