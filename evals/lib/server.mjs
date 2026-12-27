// MCP server for one eval run. It relays to the real `computer-link mcp`, so
// the instructions, tool descriptions and `run_command` are those of the binary
// under test. Tools that need a second computer's host are answered here.
import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';
import { spawn } from 'node:child_process';
import * as pool from './pool.mjs';
import { devices, copy } from './fleet.mjs';

const { CL_EVAL_BIN, CL_EVAL_ENV } = process.env;
const override = (name) => {
  const f = path.join(CL_EVAL_ENV, name);
  return fs.existsSync(f) ? fs.readFileSync(f, 'utf8') : null;
};
const instructions = override('instructions.md'), tools = JSON.parse(override('tools.json') ?? '{}');
const child = spawn(path.join(CL_EVAL_BIN, 'computer-link.exe'), ['mcp'], { stdio: ['pipe', 'pipe', 'inherit'], windowsHide: true });
const send = (m) => process.stdout.write(JSON.stringify(m) + '\n');
child.on('exit', (c) => process.exit(c ?? 0));

const here = {
  list_devices: () => devices,
  pool_status: () => pool.poolStatus(),
  pool_jobs: () => pool.jobs(),
  pool_submit: (a) => pool.submit(a),
  pool_wait: (a) => pool.wait(a.run_id, Math.min(a.timeout_seconds ?? 300, 540), a.out),
  pool_logs: (a) => pool.logs(a.run_id),
  pool_cancel: (a) => pool.cancel(a.run_id ?? a.target),
  pool_run: async (a) => pool.wait(pool.submit(a).run_id),
  send_files: (a) => copy('send', a),
  get_files: (a) => copy('get', a),
  sync_folder: (a) => copy('sync', a),
};
const relayed = ['run_command'];

readline.createInterface({ input: child.stdout }).on('line', (line) => {
  const m = JSON.parse(line);
  if (m.result?.instructions && instructions) m.result.instructions = instructions;
  for (const t of m.result?.tools ?? []) if (tools[t.name]) Object.assign(t, tools[t.name]);
  send(m);
});
readline.createInterface({ input: process.stdin }).on('line', async (line) => {
  const m = JSON.parse(line), name = m.params?.name;
  if (m.method !== 'tools/call' || relayed.includes(name)) return child.stdin.write(line + '\n');
  let text, isError = false;
  try {
    if (!here[name]) throw Error(`${name} is not available right now`);
    text = JSON.stringify(await here[name](m.params.arguments ?? {}), null, 2);
  } catch (e) { text = e.message; isError = true; }
  send({ jsonrpc: '2.0', id: m.id, result: { content: [{ type: 'text', text }], isError, resultType: 'complete' } });
}).on('close', () => child.kill());
