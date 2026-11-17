// node stdin-tap.mjs LOGFILE -- CMD ARGS...
// Runs CMD with this process's stdin copied to it, and every line of that
// stdin appended to LOGFILE.
import { spawn } from 'node:child_process';
import { createWriteStream } from 'node:fs';

const [log, , cmd, ...args] = process.argv.slice(2);
const out = createWriteStream(log, { flags: 'a' });
const child = spawn(cmd, args, { stdio: ['pipe', 'inherit', 'inherit'] });
let pending = '';
process.stdin.on('data', d => {
    pending += d.toString('utf8');
    const lines = pending.split('\n');
    pending = lines.pop();
    for (const l of lines) out.write(`${l}\n`);
    child.stdin.write(d);
});
process.stdin.on('end', () => child.stdin.end());
child.stdin.on('error', () => {});
child.on('exit', (code, sig) => {
    out.end(() => process.exit(code ?? (sig ? 1 : 0)));
});
for (const s of ['SIGTERM', 'SIGINT']) process.on(s, () => child.kill(s));
