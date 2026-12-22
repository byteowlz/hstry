import { mkdir, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import type { ConformanceCase } from '../conformance.ts';

const start = 1782900000000;
const line = (value: unknown) => JSON.stringify(value) + '\n';
const header = { type: 'session', version: 4, id: 'main', createdAt: start, cwd: '/work/test', delegationDepth: 0 };
const event = (type: string, n: number, data: unknown) => line({ type, time: start + n, data });
const user = (text: string) => event('user/message', 2, { source: { kind: 'user' }, content: [{ type: 'text', text }] });

export const cases: ConformanceCase[] = [{
  name: 'multi-frame-and-child',
  async setup(home) {
    const root = join(home, '.dsh', 'sessions');
    const main = join(root, 'workspace', 'main');
    const child = join(root, 'workspace', 'child');
    await mkdir(main, { recursive: true });
    await mkdir(child, { recursive: true });
    const call = { type: 'tool-call', id: 'c1', name: 'list', arguments: { path: '.' } };
    const frames = [
      line(header),
      event('model/selection', 1, { provider: 'example', model: 'model-a' }) + user('List files'),
      event('user/message', 3, { source: { kind: 'system' }, content: 'injected context' }),
      event('assistant/message', 4, { message: { content: [call] } }),
      event('tool/call', 5, { callId: call.id, name: call.name, arguments: call.arguments }),
      event('tool/result', 6, { message: { toolCallId: call.id, content: [{ type: 'text', text: 'one.txt' }], isError: false } }),
      event('assistant/message', 7, { message: { content: [{ type: 'text', text: 'One file.' }] } }),
      event('session/title', 8, { title: 'Files' }),
    ];
    await writeFile(join(main, 'session.v4.jsonl.zstd'), Buffer.concat(frames.map(s => Bun.zstdCompressSync(Buffer.from(s)))));
    await writeFile(join(child, 'session.v4.jsonl'), line({ ...header, id: 'child', parentSession: 'main',
      delegationDepth: 1, createdAt: start + 1 }) + user('Check file'));
    return root;
  },
}];
