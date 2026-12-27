// `cl` for the agent's shell. `cl run` and all help come from the binary under
// test; the pool and file commands use the same simulation as the MCP tools.
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import * as pool from './pool.mjs';
import { devices, copy } from './fleet.mjs';
const argv = process.argv.slice(2);
const real = () => {
  const r = spawnSync(path.join(process.env.CL_EVAL_BIN, 'computer-link.exe'), argv, { stdio: 'inherit', windowsHide: true });
  process.exit(r.status ?? 255);
};
const print = (o) => console.log(JSON.stringify(o, null, 2));
const cut = argv.indexOf('--'), opts = cut < 0 ? argv : argv.slice(0, cut), rest = cut < 0 ? [] : argv.slice(cut + 1);
const opt = (n) => { const i = opts.findIndex((a) => a === '--' + n || a.startsWith(`--${n}=`)); return i < 0 ? undefined : opts[i].includes('=') ? opts[i].split('=')[1] : opts[i + 1]; };
const words = opts.filter((a, i) => !a.startsWith('--') && !(opts[i - 1]?.startsWith('--') && !['--json', '--detach', '--checksum'].includes(opts[i - 1])));
try {
  if (argv.length === 0) { console.error('the launcher is not available here'); process.exit(1); }
  if (argv[0] === 'run' || opts.some((a) => a === '--help' || a === '-h' || a === '--version') || argv[0] === 'help') real();
  else if (argv[0] === 'devices') print(devices);
  else if (argv[0] === 'send') print(copy('send', { device: words[1], paths: words.slice(2), to: opt('to'), create_dirs: true }));
  else if (argv[0] === 'get') print(copy('get', { device: words[1], paths: words.slice(2), to: opt('to') ?? '.' }));
  else if (argv[0] === 'sync') print(copy('sync', { device: words[1], local: words[2], remote: words[3], direction: opts.includes('--pull') ? 'pull' : 'push' }));
  else if (argv[0] === 'pool') {
    const id = words[2], sub = words[1];
    if (sub === 'submit' || sub === 'run') {
      const a = { command: rest.length ? rest : words.slice(2), job: opt('job'), owner: opt('owner'), out: opt('out'), target: opt('target'), timeout_seconds: opt('timeout') };
      const s = pool.submit(a);
      if (sub === 'submit') print(s); else { const w = await pool.wait(s.run_id); print(w); process.exitCode = w.exit_code; }
    } else if (sub === 'wait') { const w = await pool.wait(id, +(opt('timeout') ?? 1e9), opt('out')); print(w); process.exitCode = w.exit_code ?? 0; }
    else if (sub === 'jobs') print(pool.jobs());
    else if (sub === 'logs') console.log(pool.logs(id).text);
    else if (sub === 'cancel') print(pool.cancel(id));
    else if (sub === 'status') print(pool.poolStatus());
    else real();
  } else real();
} catch (e) { console.error('[cl ERROR]', e.message); process.exit(1); }
