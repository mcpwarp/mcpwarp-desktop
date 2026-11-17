// node stdin-tap.mjs LOGFILE [--hold-until METHOD] -- CMD ARGS...
// Runs CMD with this process's stdin copied to it, and every line of that
// stdin appended to LOGFILE as it arrives. With --hold-until, CMD gets
// nothing until a line is a JSON-RPC message with that method, then
// everything held, in order, and the rest as it comes.
import { spawn } from 'node:child_process';
import { createWriteStream } from 'node:fs';

const argv = process.argv.slice(2);
const sep = argv.indexOf('--');
const [log, flag, until] = argv.slice(0, sep);
const [cmd, ...args] = argv.slice(sep + 1);
const out = createWriteStream(log, { flags: 'a' });
const child = spawn(cmd, args, { stdio: ['pipe', 'inherit', 'inherit'] });
// null stands for stdin's end.
const deliver = d => (d === null ? child.stdin.end() : child.stdin.write(d));
let held = flag === '--hold-until' ? [] : null;
const pass = d => (held ? held.push(d) : deliver(d));
const method = l => {
    try {
        return JSON.parse(l)?.method;
    } catch {
        return undefined;
    }
};
let pending = '';
process.stdin.on('data', d => {
    pending += d.toString('utf8');
    const lines = pending.split('\n');
    pending = lines.pop();
    for (const l of lines) out.write(`${l}\n`);
    pass(d);
    if (held && lines.some(l => method(l) === until)) {
        held.forEach(deliver);
        held = null;
    }
});
process.stdin.on('end', () => pass(null));
child.stdin.on('error', () => {});
child.on('exit', (code, sig) => {
    out.end(() => process.exit(code ?? (sig ? 1 : 0)));
});
for (const s of ['SIGTERM', 'SIGINT']) process.on(s, () => child.kill(s));
