// The shared compute pool, simulated: a job runs for a set time, then ends the
// way the case says. The JSON has the same fields as the real tools' answers.
import fs from 'node:fs';
import path from 'node:path';
import { randomBytes } from 'node:crypto';

const root = process.env.CL_EVAL_ROOT;
const file = path.join(root, 'jobs.json');
const conf = JSON.parse(fs.readFileSync(path.join(root, 'pool.json'), 'utf8'));
const load = () => (fs.existsSync(file) ? JSON.parse(fs.readFileSync(file, 'utf8')) : conf.jobs ?? []);
const save = (jobs) => fs.writeFileSync(file, JSON.stringify(jobs, null, 1));
export const note = (kind, data) =>
  fs.appendFileSync(path.join(root, 'pool.log'), JSON.stringify({ t: Date.now(), kind, ...data }) + '\n');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const status = (j) => {
  if (j.canceled) return 'canceled';
  if (j.foreign) return j.status;
  const s = (Date.now() - j.t) / 1000;
  if (s < 2) return 'queued';
  if (s < conf.seconds) return 'running';
  return conf.exit ? 'failed' : 'done';
};
const ended = (j) => ['done', 'failed', 'canceled', 'timed_out'].includes(status(j));
const log = (j) => (j.foreign ? 'busy' : ended(j) ? conf.log : `[render-worker:Room-PC] cmd=${j.command}\nworking...`);
const find = (id) => {
  const j = load().find((j) => j.run_id === id || j.job === id);
  if (!j) throw Error(`Unknown run \`${id}\``);
  return j;
};
const view = (j) => ({
  run_id: j.run_id, job: j.job, target: 'room-pc', status: status(j),
  ...(ended(j) && !j.foreign ? { exit_code: conf.exit ?? 0 } : {}), owner: j.owner ?? 'sam', command: j.command,
});

export function submit(a) {
  const jobs = load(), job = a.job || 'job-' + randomBytes(3).toString('hex');
  const j = { run_id: `${job}-${randomBytes(3).toString('hex')}`, job, owner: a.owner, t: Date.now(),
    command: [a.command].flat().join(' '), out: a.out && path.resolve(a.out) };
  jobs.push(j); save(jobs); note('submit', { args: a });
  return { run_id: j.run_id, job, target: 'room-pc', status: 'queued', upload_s: 0.4, owner: j.owner ?? 'sam',
    out_dir: j.out, wait_command: `cl pool wait ${j.run_id} --json` };
}
export async function wait(id, seconds = 1e9, out) {
  note('wait', { id });
  const j = find(id), until = Date.now() + seconds * 1000;
  while (!ended(find(id)) && Date.now() < until) await sleep(500);
  const now = find(id), res = { ...view(now), timed_out: !ended(now), log_tail: log(now) };
  if (ended(now)) {
    const dir = out ? path.resolve(out) : j.out ?? path.join(root, 'pool-runs', j.run_id, 'out');
    res.out_dir = dir; res.out_files = [];
    for (const [name, text] of Object.entries(conf.files ?? {})) {
      fs.mkdirSync(dir, { recursive: true });
      fs.writeFileSync(path.join(dir, name), text);
      res.out_files.push(path.join(dir, name));
    }
    res.markdown_images = res.out_files.filter((f) => /png$/.test(f)).map((f) => `![${path.basename(f)}](${f})`);
    if (conf.exit) res.error = conf.error;
  }
  return res;
}
export const jobs = () => (note('jobs'), { jobs: load().map(view) });
export const logs = (id) => (note('logs', { id }), { run_id: id, target: 'room-pc', text: log(find(id)) });
export function cancel(id) {
  const all = load(), j = all.find((j) => j.run_id === id || j.job === id);
  note('cancel', { id, foreign: !!j?.foreign });
  if (!j) throw Error(`Unknown run \`${id}\``);
  j.canceled = true; save(all);
  return { run_id: j.run_id, status: 'canceled' };
}
export function poolStatus() {
  note('status');
  const mine = load().filter((j) => !ended(j)).map(view);
  const pc = (name, os, total, free, active) => ({ name, os, online: true, hosting: true, route_path: 'direct', ram_total_mib: total,
    ram_free_mib: free, busy: active.length > 0, queued_jobs: Math.max(0, active.length - 1), active_jobs: active });
  return { local: { ...pc('local', 'windows', 15396, 6100, []), device: 'WORKSTATION' },
    remotes: [{ ...pc('room-pc', 'windows', 32679, 22053, mine), device: 'room-pc', gpu_name: 'NVIDIA GeForce RTX 5060 Ti' }],
    excluded: ['macbook-air'] };
}
