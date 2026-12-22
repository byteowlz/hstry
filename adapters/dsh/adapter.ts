import { readFile, readdir, stat } from 'node:fs/promises';
import { homedir } from 'node:os';
import { basename, join } from 'node:path';
import { isUnderAnyCanonicalRoot, runAdapter, textPart, toolCallPart, toolResultPart } from '../types/index.ts';
import type { Adapter, CanonPart, Conversation, Message, ParseOptions } from '../types/index.ts';

const root = join(process.env.DSH_HOME || join(homedir(), '.dsh'), 'sessions');
const logName = /^session\.v4\.jsonl(?:\.zstd)?$/;

// sessions/<workspace>/<session id>/session.v4.jsonl[.zstd]
async function* logs(path: string, depth = 0): AsyncGenerator<string> {
  if (!depth && (await stat(path)).isFile()) {
    if (logName.test(basename(path))) yield path;
    return;
  }
  const entries = await readdir(path, { withFileTypes: true });
  entries.sort((a, b) => a.name.localeCompare(b.name));
  for (const entry of entries) {
    const file = join(path, entry.name);
    if (entry.isFile() && logName.test(entry.name)) yield file;
    else if (entry.isDirectory() && depth < 2) yield* logs(file, depth + 1);
  }
}

async function decode(file: string): Promise<string> {
  const bytes = await readFile(file);
  if (!file.endsWith('.zstd')) return bytes.toString('utf8');
  // DSH appends independent frames. Node's one-shot decoder stops at the first.
  if (typeof Bun !== 'undefined') return new TextDecoder().decode(Bun.zstdDecompressSync(bytes));
  const { zstdDecompressSync } = await import('node:zlib');
  const chunks: Buffer[] = [];
  for (let offset = 0; offset < bytes.length;) {
    const { buffer, engine } = zstdDecompressSync(bytes.subarray(offset), { info: true }) as unknown as {
      buffer: Buffer; engine: { bytesWritten: number };
    };
    if (!engine.bytesWritten) throw new Error('Invalid DSH Zstandard frame');
    chunks.push(buffer);
    offset += engine.bytesWritten;
  }
  return Buffer.concat(chunks).toString('utf8');
}

type Block = { type: 'text'; text: string } | { type: 'tool-call'; id: string; name: string; arguments: unknown };

function blocks(content: string | Block[] | undefined): Block[] {
  if (typeof content === 'string') return [{ type: 'text', text: content }];
  return Array.isArray(content) ? content : [];
}

function parseLog(raw: string, opts: ParseOptions): Conversation | null {
  const lines = raw.split('\n');
  const header = JSON.parse(lines[0]);
  if (header?.type !== 'session' || header.version !== 4 || !header.id || !Number.isInteger(header.createdAt)) return null;
  const messages: Message[] = [];
  const chat: Conversation = {
    externalId: header.id, workspace: header.cwd, createdAt: header.createdAt,
    parentExternalId: header.parentSession, messages,
    metadata: { delegationDepth: header.delegationDepth, origin: header.origin },
  };
  const tools = opts.includeTools !== false;
  let updated = chat.createdAt;
  for (const line of lines.slice(1)) {
    if (!line.trim()) continue;
    let event;
    try { event = JSON.parse(line); } catch { continue; }
    const { type, time, data } = event ?? {};
    if (!data || !Number.isInteger(time)) continue;
    if (type === 'session/title') chat.title = data.title;
    else if (type === 'model/selection') {
      chat.model = data.model;
      chat.provider = data.provider;
    } else if (type === 'tool/result' && tools) {
      const m = data.message;
      if (!m?.toolCallId) continue;
      const content = blocks(m.content).flatMap(b => b.type === 'text' ? [b.text] : []).join('\n');
      messages.push({ role: 'tool', content, createdAt: time,
        parts: [toolResultPart(m.toolCallId, content, { isError: m.isError })] });
    } else if (type === 'assistant/message' || type === 'user/message') {
      const user = type === 'user/message';
      const m = user ? data : data.message;
      if (!m || (user && m.source?.kind !== 'user')) continue;
      const parts: CanonPart[] = [];
      const text: string[] = [];
      // tool/call repeats the assistant block. Ignore it and request/context events.
      for (const b of blocks(m.content)) {
        if (b.type === 'text' && b.text) {
          text.push(b.text);
          parts.push(textPart(b.text));
        } else if (!user && tools && b.type === 'tool-call') {
          parts.push(toolCallPart(b.id, b.name, b.arguments));
        }
      }
      if (!parts.length) continue;
      const model = user ? undefined : m.source?.model ?? chat.model;
      if (model) chat.model = model;
      if (!user && m.source?.provider) chat.provider = m.source.provider;
      messages.push({ role: user ? 'user' : 'assistant', content: text.join('\n'), parts, createdAt: time, model });
    } else continue;
    updated = Math.max(updated, time);
  }
  chat.updatedAt = updated;
  return messages.length && updated >= (opts.since ?? 0) ? chat : null;
}

const adapter: Adapter = {
  info: () => ({ name: 'dsh', displayName: 'DeepSeek Harness', version: '1.0.0', defaultPaths: [root] }),
  async detect(path) {
    if (!isUnderAnyCanonicalRoot(path, [root])) return null;
    try {
      for await (const file of logs(path)) if (file) return 0.95;
    } catch { return null; }
    return null;
  },
  async parse(path, opts = {}) {
    const chats: Conversation[] = [];
    for await (const file of logs(path)) {
      try {
        const chat = parseLog(await decode(file), opts);
        if (chat) chats.push(chat);
      } catch (error) {
        if (error instanceof TypeError) throw error;
        console.warn('Skipping unreadable DeepSeek Harness session');
      }
    }
    chats.sort((a, b) => b.createdAt - a.createdAt);
    return opts.limit ? chats.slice(0, opts.limit) : chats;
  },
};

runAdapter(adapter);
