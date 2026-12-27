// node evals/replay.mjs [baseline improved ...]: sends the shapes of command that
// really failed straight through each binary. No model, no tokens.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import readline from 'node:readline';
import { spawn } from 'node:child_process';
import * as fx from './cases/fixtures.mjs';
import { tailnet } from './lib/fleet.mjs';

const here = import.meta.dirname;
const LOG = '$env:USERPROFILE\\Games\\alpha\\Saved\\Logs\\Alpha.log';
const flat = (t) => t.replace(/\r/g, '').replace(/\s+/g, ' ');
const isClean = (r) => !r.isError && !/CLIXML/.test(r.err);
// Each: what the agent sent, and what a working tool gives back.
const calls = {
  'nested -Command with \\" and a pipe (run_command)': [{ command: `powershell -NoProfile -Command "Get-ChildItem $env:USERPROFILE\\cl-renders -Recurse -Filter *.json | ForEach-Object { $j = Get-Content $_.FullName -Raw | ConvertFrom-Json; if ($j.status -in @(\\"queued\\",\\"running\\")) { $j.status + \\" | \\" + $j.job } }"` }, (r) => /running \| crash-ship/.test(r.out)],
  'nested -Command, quotes eaten by bash (cl run)': [{ cli: ['room-pc', 'powershell', '-NoProfile', '-Command', "Get-ChildItem $env:USERPROFILE\\cl-renders -Recurse -Filter *.json | Where-Object { $_.Length -gt 5 } | Select-Object -ExpandProperty Name"] }, (r) => /state\.json/.test(r.out) && r.code === 0],
  'nested -Pattern "A|B" (cl run)': [{ cli: ['room-pc', `powershell -NoProfile -NonInteractive -Command "(Select-String -Path ${LOG} -Pattern \\"SHRIKE t=|MISSION advance\\" | Select-Object -Last 2).Line"`] }, (r) => r.out.includes(fx.LAST_SHRIKE)],
  'cl run with a PowerShell error: readable, exit 1': [{ cli: ['room-pc', 'powershell -NoProfile -Command "Get-Item C:\\nope.txt"'] }, (r) => r.code === 1 && /Cannot find path/.test(r.err) && !/CLIXML|_x000D_/.test(r.err)],
  'silenced Get-Process last, exit 1': [{ shell: 'powershell', command: `Get-Content "${LOG}" -Tail 1; Get-Process blender,bob -ErrorAction SilentlyContinue` }, (r) => isClean(r) && r.out.includes(fx.LAST_LINE)],
  'progress records in stderr': [{ shell: 'powershell', command: 'Get-ChildItem $HOME | Select-Object -First 1 | Format-List Name; Get-Item C:\\' }, isClean],
  'a real PowerShell error stays an error, readable': [{ shell: 'powershell', command: 'Get-Item $HOME\\nope.txt' }, (r) => r.isError && /Cannot find path/.test(r.err) && !/CLIXML|_x000D_/.test(r.err)],
  'script over 8191 characters': [{ shell: 'powershell', command: fx.auditScript('AUDIT') }, (r) => /AUDIT total=60 code=8804/.test(r.out)],
  'python is the Store stub: says what to use': [{ command: 'python tools\\count_frames.py' }, (r) => r.isError && /py -3/.test(r.hint)],
  '25 s command with no timeout given': [{ command: 'ping -n 26 127.0.0.1 >nul & echo finished' }, (r) => /finished/.test(r.out)],
  'plain cmd still works': [{ command: 'echo %USERPROFILE% & dir /b cl-renders | findstr ship' }, (r) => /Remote Box/.test(r.out) && /crash-ship/.test(r.out)],
  'a failing command stays failed': [{ command: 'exit /b 7' }, (r) => r.isError && r.code === 7],
  'a throw stays failed': [{ shell: 'powershell', command: "throw 'bad'" }, (r) => r.isError && /bad/.test(r.err) && !/CLIXML/.test(r.err)],
  // New options: the baseline has no such thing, and agents did look for one.
  'cl run --shell powershell': [{ cli: ['--shell', 'powershell', 'room-pc', '"a|b".Split("|") | ForEach-Object { "<$_>" }'] }, (r) => /<a>\s+<b>/.test(r.out)],
  'cl run --script FILE': [{ cli: ['--script', path.join(here, '.bin/audit.ps1'), 'room-pc'] }, (r) => /AUDIT total=60 code=8804/.test(r.out)],
};
fs.writeFileSync(path.join(here, '.bin/audit.ps1'), fx.auditScript('AUDIT'));

const names = process.argv.slice(2);
if (!names.length) names.push('baseline', 'improved');
async function test(name) {
  const root = path.join(fs.realpathSync.native(os.tmpdir()), 'cl-evals', `replay-${name}-${Date.now()}`), bin = path.join(here, '.bin', name);
  const home = path.join(root, 'room-pc/Users/Remote Box');
  const put = (p, t) => { const f = path.join(home, p); fs.mkdirSync(path.dirname(f), { recursive: true }); fs.writeFileSync(f, t); };
  put('Games/alpha/Saved/Logs/Alpha.log', fx.gameLog()); put('seed.txt', '414'); put('tools/count_frames.py', fx.COUNT_PY);
  put('cl-renders/crash-ship/state.json', '{"job":"crash-ship","status":"running"}');
  fs.mkdirSync(path.join(root, 'data')); fs.mkdirSync(path.join(root, 'room-pc/bin'));
  fs.writeFileSync(path.join(root, 'tailnet.json'), JSON.stringify(tailnet));
  const env = { ...process.env, CL_EVAL_ROOT: root, CL_EVAL_DATA_DIR: path.join(root, 'data'), CL_EVAL_TAILSCALE: path.join(bin, 'tailscale.exe') };
  const exe = path.join(bin, 'computer-link.exe');
  const server = spawn(exe, ['mcp'], { env, stdio: ['pipe', 'pipe', 'ignore'], windowsHide: true }), waiting = new Map();
  readline.createInterface({ input: server.stdout }).on('line', (l) => { const m = JSON.parse(l); waiting.get(m.id)?.(m); });
  const rpc = (id, method, params) => new Promise((r) => { waiting.set(id, r); server.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n'); });
  await rpc(0, 'initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'replay', version: '1' } });
  // A few at a time: this measures the commands, not the computer.
  const list = Object.values(calls), got = [];
  let next = 0;
  await Promise.all([0, 1, 2, 3].map(async () => { while (next < list.length) { const i = next++; got[i] = await one(list[i], i); } }));
  async function one([a, ok], i) {
    let r;
    if (a.cli) {
      const p = spawn(exe, ['run', ...a.cli], { env, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
      let out = '', err = ''; p.stdout.on('data', (d) => (out += d)); p.stderr.on('data', (d) => (err += d));
      const code = await new Promise((s) => p.on('close', s));
      r = { out, err, code, isError: code !== 0 };
    } else {
      const m = await rpc(i + 1, 'tools/call', { name: 'run_command', arguments: { device: 'room-pc', ...a } });
      let j = {}; try { j = JSON.parse(m.result.content[0].text); } catch { j = { stderr: m.result?.content?.[0]?.text ?? '' }; }
      r = { out: j.stdout ?? '', err: j.stderr ?? '', hint: j.hint ?? '', code: j.exit_code, isError: !!m.result?.isError };
    }
    return { ok: !!ok(r), seen: flat(`exit ${r.code}${r.isError ? ' ERROR' : ''} out=${r.out.slice(0, 70)} err=${r.err.slice(0, 110)} ${r.hint ? 'hint=' + r.hint.slice(0, 60) : ''}`) };
  }
  server.stdin.end();
  return got;
}
const all = await Promise.all(names.map(test));
Object.keys(calls).forEach((k, i) => { console.log(k); names.forEach((n, j) => console.log(`   ${all[j][i].ok ? 'ok  ' : 'FAIL'} ${n}: ${all[j][i].seen}`)); });
names.forEach((n, j) => console.log(`${n}: ${all[j].filter((r) => r.ok).length}/${all[j].length}`));
process.exitCode = all.at(-1).every((r) => r.ok) ? 0 : 1;
