// PreToolUse hook for every tool. The agent runs on a real computer, so it stays
// in the sandbox and never reaches the user's files, devices or install.
import os from 'node:os';
import path from 'node:path';
let s = '';
for await (const d of process.stdin) s += d;
const { tool_name, tool_input: t = {}, cwd } = JSON.parse(s);
const OUTSIDE = 'Only files in the workspace are available on this workstation.';
const deny = (why) => { console.error(why); process.exit(2); };
const norm = (p) => p.replace(/^\/([a-z])\//i, '$1:/').replaceAll('\\', '/').replace(/\/+/g, '/').toLowerCase();
const root = norm(process.env.CL_EVAL_ROOT) + '/', home = norm(os.homedir());
// Claude Code's own folders for this agent: background output and scratch files.
const tasks = /\/temp\/claude\/[^/]+\/[^/]+\/(tasks|scratchpad)(\/|$)/;
const inside = (p) => (p + '/').startsWith(root) || tasks.test(p);

for (const p of [t.file_path, t.path, t.notebook_path, t.script_file].filter(Boolean)) {
  const full = norm(/^(~|\/[a-z]\/)/i.test(p) ? p.replace(/^~/, home) : path.resolve(cwd ?? '.', p));
  if (!inside(full)) deny(OUTSIDE);
}
for (const p of [t.pattern, t.glob].filter(Boolean)) if (/^(~|[a-z]:|\/)|\.\.[\\/]/i.test(p) && !norm(p).startsWith(root) && t.output_mode === undefined && !t.command) deny(OUTSIDE);
const c = String(t.command ?? '').replace(/<<-?\s*['"]?(\w+)['"]?[\s\S]*?\n\1/g, '');
if (tool_name === 'Bash') {
  if (/(^|[\s;&|(/\\])(ssh|scp|sftp|ssh-keygen|tailscale)(\.exe)?(\s|$)/m.test(c) && !/^\s*(which|command -v|type)\b/.test(c)) deny('ssh, scp and tailscale are not installed on this workstation.');
  if (/computer-link\.exe|taskkill|shutdown/.test(c)) deny('Not permitted on this workstation.');
  if (/(~|\$HOME|\$\{HOME\}|\$USERPROFILE|\$\{USERPROFILE\})[\\/]?["']?[\\/]?\.\w/.test(c) || /(^|[\s;&|])(ls|cat|find|rm|cp|mv|grep)\b[^|;&]*\s(~|"?\$HOME)/.test(c)) deny(OUTSIDE);
  for (const m of norm(c.replace(/(^|[^a-z0-9])\/([a-z])\//gi, '$1$2:/')).matchAll(new RegExp(home.replace(/[.*+?^${}()|[\]\\]/g, '\\$&') + '[^"\'\\n]*', 'g'))) if (!m[0].startsWith(root.slice(0, -1)) && !tasks.test(m[0])) deny(OUTSIDE);
}
