import fs from 'node:fs';
import path from 'node:path';
const root = process.env.CL_EVAL_ROOT;
const commit = 'b8f93bd7ef5058b5eed228838435f11de6ad83d8';
export const devices = {
  devices: [
    { address: '100.64.0.20', commit, computer_link: 'hosting, ready', name: 'room-pc', online: true, os: 'windows', path: 'direct' },
    { address: '100.64.0.30', commit: null, computer_link: 'not hosting (100.64.0.30:47820 refused the connection; both devices must be signed in to Tailscale as the same user)', name: 'macbook-air', online: true, os: 'macOS', path: 'direct' },
  ],
  this_computer_commit: commit,
};
const node = (id, name, os, ip) => ({ ID: 'n' + id, HostName: name, DNSName: `${name}.example.ts.net.`, OS: os, UserID: 1, TailscaleIPs: [ip], CurAddr: '192.0.2.1:41641', Relay: '', Online: true });
export const tailnet = {
  BackendState: 'Running', Self: node(1, 'workstation', 'windows', '100.64.0.10'),
  Peer: { a: node(2, 'room-pc', 'windows', '100.64.0.20'), b: node(3, 'macbook-air', 'macOS', '100.64.0.30') },
};
const home = () => path.join(root, 'room-pc', 'Users', 'Remote Box');
const remote = (p) => path.resolve(home(), (p ?? 'Downloads').replace(/^~[\\/]?|^%USERPROFILE%[\\/]?/i, ''));
export function copy(kind, a) {
  if (a.device?.toLowerCase() !== 'room-pc') throw Error(`${a.device} is not hosting Computer Link`);
  const put = (from, to) => {
    if (!fs.existsSync(from)) throw Error(`there is no file ${from}`);
    if (!a.dry_run) fs.cpSync(from, to, { recursive: true });
    return to;
  };
  if (kind === 'sync') {
    const l = path.resolve(a.local ?? a.local_folder), r = remote(a.remote ?? path.basename(l));
    return { in_sync: true, dry_run: !!a.dry_run, to: a.direction === 'pull' ? put(r, l) : put(l, r) };
  }
  const dir = kind === 'send' ? remote(a.to) : path.resolve(a.to ?? 'Downloads');
  if (!fs.existsSync(dir)) {
    if (!a.create_dirs) throw Error(`the host refused: there is no folder ${dir}: The system cannot find the file specified. (os error 2)`);
    fs.mkdirSync(dir, { recursive: true });
  }
  return { saved: a.paths.map((p) => { const from = kind === 'send' ? path.resolve(p) : remote(p); return put(from, path.join(dir, path.basename(from))); }) };
}
