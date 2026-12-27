// node evals/build.mjs <name>: builds the working tree and keeps the binary as
// evals/.bin/<name>/, with the ssh and tailscale stand-ins beside it.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
const here = import.meta.dirname, root = path.dirname(here), name = process.argv[2];
if (!/^[\w-]+$/.test(name ?? '')) throw Error('usage: node evals/build.mjs <name>');
if (process.platform !== 'win32') throw Error('the evals need Windows: they run real cmd.exe and PowerShell');
const run = (c, a) => execFileSync(c, a, { cwd: root, stdio: ['ignore', 'pipe', 'inherit'], maxBuffer: 1e9 }).toString();
const target = path.join(here, '.target');
run('cargo', ['build', '-j', '8', '--target-dir', target, '--features', 'agent-eval', '--bin', 'computer-link']);
const out = path.join(here, '.bin', name);
fs.mkdirSync(out, { recursive: true });
// A debug build needs more than Windows' 1 MB stack to parse its arguments.
const exe = fs.readFileSync(path.join(target, 'debug/computer-link.exe'));
exe.writeBigUInt64LE(16n << 20n, exe.readUInt32LE(0x3c) + 24 + 72);
fs.writeFileSync(path.join(out, 'computer-link.exe'), exe);
run('rustc', ['-O', '-o', path.join(out, 'ssh.exe'), path.join(here, 'shim/shim.rs')]);
fs.copyFileSync(path.join(out, 'ssh.exe'), path.join(out, 'tailscale.exe'));
console.log('built', out);
