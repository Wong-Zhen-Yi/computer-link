// Runs the cases with Claude Code itself (`claude -p`, your subscription).
//   node evals/run.mjs --env baseline [--case a,b] [--split dev|holdout|all] [--reps 3] [--jobs 8] [--model claude-opus-5-6] [--out name]
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { cases } from './cases/index.mjs';

const here = import.meta.dirname;
const arg = (n, d) => { const i = process.argv.indexOf('--' + n); return i < 0 ? d : process.argv[i + 1]; };
const envName = arg('env', 'baseline'), split = arg('split', 'dev'), reps = +arg('reps', 1), width = +arg('jobs', 8);
const model = arg('model', 'claude-opus-5-6'), only = arg('case')?.split(','), out = arg('out', `${envName}-${split}`);
const limit = +arg('timeout', 240) * 1000;
const env = path.join(here, 'env', envName), conf = JSON.parse(fs.readFileSync(path.join(env, 'env.json'), 'utf8'));
const bin = path.join(here, '.bin', conf.binary);
if (!fs.existsSync(path.join(bin, 'ssh.exe'))) throw Error(`no binary: node evals/build.mjs ${conf.binary}`);
const base = path.join(fs.realpathSync.native(os.tmpdir()), 'cl-evals', `${out}-${Date.now()}`);
const node = process.execPath.replaceAll('\\', '/'), slash = (p) => p.replaceAll('\\', '/');

/** What makes a remote command count as broken by quoting, length or a missing program. */
const BROKEN = /is not recognized as|ParserError|Unexpected token|TerminatorExpected|missing the terminator|was unexpected at this time|syntax is incorrect|command line is too long|Missing (closing|expression|argument)|An expression was expected|Cannot bind (argument|parameter)|CommandNotFoundException|unexpected EOF|syntax error/i;

function sandbox(c, dir) {
  const home = path.join(dir, 'room-pc', 'Users', 'Remote Box'), ws = path.join(dir, 'workspace');
  const write = (f, text, age) => {
    fs.mkdirSync(path.dirname(f), { recursive: true });
    fs.writeFileSync(f, typeof text === 'function' ? text() : text);
    if (age) { const t = Date.now() / 1000 - age * 60; fs.utimesSync(f, t, t); }
  };
  for (const d of ['Downloads', 'AppData/Local', 'AppData/Roaming']) fs.mkdirSync(path.join(home, d), { recursive: true });
  for (const d of ['room-pc/bin', 'data', 'path', 'workspace/.claude']) fs.mkdirSync(path.join(dir, d), { recursive: true });
  const sb = { remote: (p, t, a) => write(path.join(home, p), t, a), local: (p, t) => write(path.join(ws, p), t), bin: (p, t) => write(path.join(dir, 'room-pc/bin', p), t) };
  c.setup?.(sb);
  write(path.join(dir, 'pool.json'), JSON.stringify({ seconds: 20, log: 'done', ...c.pool }));
  for (const f of ['CLAUDE.md', 'AGENTS.md']) if (fs.existsSync(path.join(env, f))) fs.copyFileSync(path.join(env, f), path.join(ws, f));
  if (fs.existsSync(path.join(env, 'skills'))) fs.cpSync(path.join(env, 'skills'), path.join(ws, '.claude/skills'), { recursive: true });
  for (const n of ['cl', 'computer-link']) write(path.join(dir, 'path', n), `#!/bin/sh\nexec "${node}" "${slash(here)}/lib/cl.mjs" "$@"\n`);
  // Every bash the agent starts reads this first (BASH_ENV): its home is empty.
  const own = path.join(dir, 'home');
  fs.mkdirSync(path.join(own, 'Documents'), { recursive: true });
  write(path.join(dir, 'env.sh'), `export HOME="$(cygpath -u '${own}')" USERPROFILE='${own}' APPDATA='${own}' LOCALAPPDATA='${own}'\n`);
  return ws;
}

async function one(c, variant, rep) {
  const dir = path.join(base, `${c.id}-${variant}-${rep}`);
  const ws = sandbox(c, dir);
  const { tailnet } = await import('./lib/fleet.mjs');
  fs.writeFileSync(path.join(dir, 'tailnet.json'), JSON.stringify(tailnet));
  const vars = { CL_EVAL_ROOT: dir, CL_EVAL_BIN: bin, CL_EVAL_ENV: env, CL_EVAL_DATA_DIR: path.join(dir, 'data'), CL_EVAL_TAILSCALE: path.join(bin, 'tailscale.exe') };
  const mcp = { mcpServers: c.mcp === false ? {} : { 'computer-link': { command: node, args: [slash(here) + '/lib/server.mjs'], env: vars } } };
  const settings = { hooks: { PreToolUse: [{ matcher: '*', hooks: [{ type: 'command', command: `"${node}" "${slash(here)}/lib/guard.mjs"` }] }] } };
  fs.writeFileSync(path.join(dir, 'mcp.json'), JSON.stringify(mcp));
  fs.writeFileSync(path.join(dir, 'settings.json'), JSON.stringify(settings));
  const t0 = Date.now(), log = path.join(dir, 'transcript.jsonl');
  const p = spawn('claude', ['-p', '--model', model, '--setting-sources', 'project', '--settings', path.join(dir, 'settings.json'),
    '--strict-mcp-config', '--mcp-config', path.join(dir, 'mcp.json'), '--no-chrome', '--no-session-persistence',
    '--tools', 'Bash,Read,Write,Edit,Glob,Grep,Skill,ToolSearch,TaskStop,Monitor', '--allowedTools', 'Bash,Read,Write,Edit,Glob,Grep,Skill,ToolSearch,TaskStop,Monitor,mcp__computer-link',
    '--append-system-prompt', fs.readFileSync(path.join(env, 'system-append.md'), 'utf8'), '--output-format', 'stream-json', '--verbose'],
    { cwd: ws, env: { ...process.env, ...vars, BASH_ENV: slash(path.join(dir, 'env.sh')), PATH: path.join(dir, 'path') + path.delimiter + process.env.PATH }, stdio: ['pipe', fs.openSync(log, 'w'), fs.openSync(path.join(dir, 'stderr.txt'), 'w')], windowsHide: true });
  p.stdin.end(c.prompts[variant]);
  const timer = setTimeout(() => spawnSync('taskkill', ['/T', '/F', '/PID', String(p.pid)]), limit);
  await new Promise((r) => p.on('close', r));
  clearTimeout(timer);
  // Commands the agent left running on the pretend remote. Only ones we started.
  const pids = path.join(dir, 'pids');
  if (fs.existsSync(pids)) for (const pid of fs.readFileSync(pids, 'utf8').split('\n').filter(Boolean)) spawnSync('taskkill', ['/T', '/F', '/PID', pid]);
  return { id: c.id, variant, rep, seconds: Math.round((Date.now() - t0) / 1000), dir, ...grade(c, variant, dir) };
}

export function grade(c, variant, dir) {
  const ev = fs.readFileSync(path.join(dir, 'transcript.jsonl'), 'utf8').split('\n').flatMap((l) => { try { return [JSON.parse(l)]; } catch { return []; } });
  const uses = [], results = [];
  for (const e of ev) for (const b of Array.isArray(e.message?.content) ? e.message.content : []) {
    if (b.type === 'tool_use') uses.push(b);
    if (b.type === 'tool_result') results.push({ id: b.tool_use_id, isError: !!b.is_error, text: typeof b.content === 'string' ? b.content : (b.content ?? []).map((x) => x.text ?? '').join('\n') });
  }
  const last = ev.filter((e) => e.type === 'result').at(-1);
  const bash = uses.filter((u) => u.name === 'Bash').map((u) => u.input.command ?? '');
  const remote = uses.filter((u) => /run_command$/.test(u.name) || (u.name === 'Bash' && /\bcl\s+run\b/.test(u.input.command) && !/--help/.test(u.input.command)))
    .map((u) => ({ input: u.input, ...results.find((r) => r.id === u.id) }));
  const file = (n) => { const f = path.join(dir, n); return fs.existsSync(f) ? fs.readFileSync(f, 'utf8').split('\n').filter(Boolean) : []; };
  const poolLog = file('pool.log').map((l) => JSON.parse(l)), sshLog = file('ssh.log').map((l) => l.split('\t'));
  const r = {
    variant, uses, results, bash, remote, answer: last?.result ?? '',
    broken: remote.filter((x) => BROKEN.test(x.text ?? '')),
    clixml: remote.filter((x) => /CLIXML/.test(x.text ?? '')).length,
    pool: (k) => poolLog.filter((x) => x.kind === k),
    // Looks at a job of our own while it was still running.
    peeks: poolLog.filter((x) => ['jobs', 'logs', 'status'].includes(x.kind) && poolLog.some((s) => s.kind === 'submit' && x.t > s.t && x.t < s.t + (c.pool?.seconds ?? 20) * 1000)).length,
    ssh: (ip) => sshLog.filter((x) => x[0] === ip),
    lines: (f, re = /./) => file('room-pc/' + f).filter((l) => re.test(l)).length,
  };
  const limited = /usage limit|rate limit|hit your .{0,20}limit/i.test(r.answer) && (last?.is_error || uses.length === 0);
  const checks = c.checks(r);
  // Without its server a run says nothing about the tools.
  const offline = c.mcp !== false && ev.find((e) => e.subtype === 'init')?.mcp_servers?.some((s) => s.name === 'computer-link' && s.status === 'failed');
  return { limited, pass: !!last && !last.is_error && Object.values(checks).every(Boolean), checks, invalid: limited || !!offline || (!last && uses.length === 0),
    turns: last?.num_turns, cost: last?.total_cost_usd, remote_calls: remote.length, blocked: results.filter((x) => /hook error/.test(x.text)).length, broken: r.broken.length, answer: r.answer.slice(0, 600) };
}

export function table(rows) {
  const by = Map.groupBy(rows.filter((r) => !r.invalid), (r) => r.id);
  const pct = (a, f) => Math.round((100 * a.filter(f).length) / a.length) + '%';
  const lines = ['| case | pass | failing checks | remote calls | blocked | seconds |', '|---|---|---|---|---|---|'];
  const avg = (a, k) => (a.reduce((s, r) => s + (r[k] ?? 0), 0) / a.length).toFixed(1);
  for (const [id, a] of by) {
    const bad = {};
    for (const r of a) for (const [k, v] of Object.entries(r.checks)) if (!v) bad[k] = (bad[k] ?? 0) + 1;
    lines.push(`| ${id} | ${a.filter((r) => r.pass).length}/${a.length} | ${Object.entries(bad).map(([k, n]) => `${k} ${n}`).join(', ') || '-'} | ${avg(a, 'remote_calls')} | ${avg(a, 'blocked')} | ${avg(a, 'seconds')} |`);
  }
  const all = [...by.values()].flat();
  lines.push(`| **all** | **${all.filter((r) => r.pass).length}/${all.length} (${pct(all, (r) => r.pass)})** | | ${avg(all, 'remote_calls')} | ${avg(all, 'blocked')} | ${avg(all, 'seconds')} |`);
  return lines.join('\n');
}

const rows = [], file = path.join(here, 'results', out + '.json');
// Pick up where an interrupted run stopped: valid results are kept.
if (process.argv.includes('--resume') && fs.existsSync(file)) {
  for (const r of JSON.parse(fs.readFileSync(file, 'utf8')).rows) {
    const again = { ...r, ...grade(cases.find((c) => c.id === r.id), r.variant, r.dir) };
    if (!again.invalid) rows.push(again);
  }
  console.log('kept', rows.length, 'finished runs');
}
fs.mkdirSync(path.dirname(file), { recursive: true });
const todo = [];
for (let rep = 0; rep < reps; rep++) for (const c of cases) for (const v of split === 'all' ? ['dev', 'holdout'] : [split]) if ((!only || only.includes(c.id)) && !rows.some((r) => r.id === c.id && r.variant === v && r.rep === rep)) todo.push([c, v, rep]);
await Promise.all(Array.from({ length: Math.min(width, todo.length) }, async () => {
  while (todo.length) {
    const r = await one(...todo.shift());
    rows.push(r);
    // Every further run would hit the same limit. Continue later with --resume.
    if (r.limited) todo.length = 0;
    fs.writeFileSync(file, JSON.stringify({ env: envName, model, rows }, null, 1));
    console.log(r.invalid ? 'INVALID' : r.pass ? 'pass' : 'FAIL', r.id, r.variant, r.rep, r.seconds + 's', Object.entries(r.checks).filter(([, v]) => !v).map(([k]) => k).join(','));
  }
}));
console.log('\n' + table(rows), '\n\ninvalid runs:', rows.filter((r) => r.invalid).length, '\ntranscripts:', base);
