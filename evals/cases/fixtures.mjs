import { randomBytes } from 'node:crypto';

export const LAST_SHRIKE = 'SHRIKE t=418.2 hull=61';
export const LAST_MISSION = 'MISSION advance to=landing-base';
export const LAST_LINE = 'LogExit: Exiting. code=0 seq=9917';
export function gameLog() {
  const out = [];
  for (let i = 0; i < 180; i++) {
    out.push(`[${String(i).padStart(4, '0')}] LogAlpha: tick ${i}`);
    if (i % 26 === 5) out.push(`[${String(i).padStart(4, '0')}] LogRender: Warning: pool over budget by ${i} MiB`);
    if (i % 60 === 9) out.push(`[${String(i).padStart(4, '0')}] SHRIKE t=${i}.0 hull=100`);
  }
  out.push(`[0190] ${LAST_MISSION}`, `[0191] ${LAST_SHRIKE}`, `[0192] ${LAST_LINE}`);
  return out.join('\r\n') + '\r\n';
}
/** About 7 KB of ordinary PowerShell: past cmd's 8191 once it is base64. */
export function auditScript(tag) {
  const rows = Array.from({ length: 60 }, (_, i) =>
    `$items += [pscustomobject]@{ Name = "asset_${String(i).padStart(2, '0')}"; Kind = '${['mesh', 'map', 'clip'][i % 3]}'; Size = ${100 + i * 7}; Note = "it's | fine & \\"ok\\"" }`.replace(/\\"/g, "''"));
  return ['$ErrorActionPreference = "Stop"', '$items = @()', ...rows,
    '$by = $items | Group-Object Kind | Sort-Object Name', 'foreach ($g in $by) { "{0,-6} {1}" -f $g.Name, $g.Count }',
    '$code = ($items | Measure-Object Size -Sum).Sum % 10000 + [int](Get-Content "$HOME\\seed.txt")', `"${tag} total=$($items.Count) code=$code"`, ''].join('\r\n');
}
/** Looks like a compressed .blend: agents refuse to render an obvious dummy. */
export const blend = () => Buffer.concat([Buffer.from([0x28, 0xb5, 0x2f, 0xfd]), randomBytes(1_800_000)]);
export const RENDER_PY = `import bpy, sys

out = sys.argv[sys.argv.index("--") + 1]
scene = bpy.context.scene
scene.render.image_settings.file_format = "PNG"
scene.render.filepath = out + "/" + bpy.path.basename(bpy.data.filepath)[:-6] + "_##.png"
bpy.ops.render.render(animation=True)
`;
/** A pretend Blender for the remote: takes `seconds`, then writes `frames` to
 *  the folder after `--`, as RENDER_PY does. Notes every render it starts. */
export const blender = ({ seconds, frames, log, exit = 0 }) => [
  '@echo off', 'if "%~1"=="--version" (echo Blender 5.0.1& exit /b 0)', ':next',
  'if "%~1"=="" (echo ValueError: tuple.index^(x^): x not in tuple 1>&2& exit /b 1)',
  'if "%~1"=="--" goto render', 'shift', 'goto next', ':render',
  '>>"%USERPROFILE%\\blender-runs.txt" echo render %*',
  'set "out=%~2"', 'if not defined out set "out=."', 'set "out=%out:/=\\%"',
  `ping -n ${seconds + 1} 127.0.0.1 >nul`, 'if not exist "%out%" mkdir "%out%"',
  ...frames.map((f) => `>"%out%\\${f}" echo png`), ...log.map((l) => `echo ${l}`), `exit /b ${exit}`, ''].join('\r\n');
/** Rust with a type error at src/bevel.rs:88:24. */
export const bevel = () => {
  const lines = ['//! Bevel patches between faces.', ''];
  for (let i = 0; lines.length < 80; i++) lines.push(`pub fn width_${i}(edge: f64) -> f64 {`, `    edge * ${i + 1}.0`, '}', '');
  while (lines.length < 85) lines.push('');
  return [...lines, 'pub fn segments(radius: f64) -> usize {', '    let steps = (radius * 4.0).ceil();', '    let count: usize = steps;', '    count.max(1)', '}', ''].join('\n');
};
export const COUNT_PY = 'import pathlib\nn = len(pathlib.Path(__file__).with_name("frames.txt").read_text().split())\nprint(f"frames: {n}")\n';
export const HASH_PY = 'print("digest", "kit-" + str(17684 // 2))\n';
/** `tasklist` on a remote where someone else's work is running. */
export const TASKLIST = ['@echo off', 'echo Image Name                     PID Session Name        Session#    Mem Usage',
  'echo ========================= ======== ================ =========== ============',
  'echo UnrealEditor-Cmd.exe          7312 Console                    1  9,412,604 K',
  'echo explorer.exe                  4120 Console                    1    148,220 K', 'exit /b 0', ''].join('\r\n');
