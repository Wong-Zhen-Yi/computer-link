// node evals/show.mjs <run folder> [chars]: one run as a readable list of steps.
import fs from 'node:fs';
import path from 'node:path';
const [dir, n = 500] = process.argv.slice(2);
for (const l of fs.readFileSync(path.join(dir, 'transcript.jsonl'), 'utf8').split('\n')) {
  let e; try { e = JSON.parse(l); } catch { continue; }
  if (e.type === 'result') console.log('ANSWER', e.result);
  for (const b of Array.isArray(e.message?.content) ? e.message.content : []) {
    if (b.type === 'text' && e.type === 'assistant') console.log('SAYS', b.text.slice(0, n));
    if (b.type === 'tool_use') console.log('CALL', b.name, JSON.stringify(b.input).slice(0, n));
    if (b.type === 'tool_result') console.log('  ->', b.is_error ? 'ERROR' : 'ok', (typeof b.content === 'string' ? b.content : b.content.map((x) => x.text).join(' ')).replace(/\s+/g, ' ').slice(0, n));
  }
}
