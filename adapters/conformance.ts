// Adapter conformance runner (trx-w4sp).
//
// Every adapters/<name>/adapter.ts must ship adapters/<name>/conformance.ts
// exporting `cases`. Each case builds a fixture inside an isolated HOME and
// the runner drives the adapter through the real JSON protocol:
//   - detect() claims the fixture path, and refuses a sibling outside its
//     canonical roots (unless the case is content-detected, e.g. exports)
//   - parse() returns conversations with integer timestamps and known roles
//   - the parsed output equals the committed expected snapshot (full value)
//
// Usage:
//   bun adapters/conformance.ts             # run all adapters
//   bun adapters/conformance.ts codex pi    # run selected adapters
//   bun adapters/conformance.ts --update    # rewrite expected snapshots

import { mkdtemp, mkdir, readdir, readFile, rm, writeFile } from 'node:fs/promises';
import { existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

export interface ConformanceCase {
  /** Stable case name; used for the expected snapshot file name. */
  name: string;
  /** Create the fixture under `home` and return the path to detect/parse. */
  setup(home: string): Promise<string>;
  /**
   * `canonical` (default): detect must claim the path and refuse a path
   * outside the adapter's canonical roots. `content`: detect must claim the
   * path, location-independent (export files). `none`: import-only, detect
   * is not exercised.
   */
  detection?: 'canonical' | 'content' | 'none';
  /** Optional extra assertions on parsed conversations. */
  check?(conversations: unknown[]): void;
}

const adaptersDir = fileURLToPath(new URL('.', import.meta.url));
const ROLES = new Set(['user', 'assistant', 'system', 'tool']);

export function adapterEnv(home: string): Record<string, string> {
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    // Never let the developer's real tool locations leak into fixtures.
    if (value === undefined || /^(XDG_|CODEX_HOME$|CLAUDE_CONFIG_DIR$|APPDATA$|LOCALAPPDATA$)/.test(key)) continue;
    env[key] = value;
  }
  return {
    ...env,
    HOME: home,
    USERPROFILE: home,
    XDG_CONFIG_HOME: join(home, '.config'),
    XDG_DATA_HOME: join(home, '.local', 'share'),
    XDG_STATE_HOME: join(home, '.local', 'state'),
    XDG_CACHE_HOME: join(home, '.cache'),
    TZ: 'UTC',
  };
}

function call(adapter: string, home: string, method: string, path: string): unknown {
  const result = Bun.spawnSync(['bun', 'run', join(adaptersDir, adapter, 'adapter.ts')], {
    cwd: home,
    env: { ...adapterEnv(home), HSTRY_REQUEST: JSON.stringify({ method, params: { path, opts: {} } }) },
  });
  if (!result.success) throw new Error(`${method} exited ${result.exitCode}: ${result.stderr.toString().trim()}`);
  return JSON.parse(result.stdout.toString());
}

/** Replace the temporary HOME so snapshots are machine-independent. */
export function normalize(value: unknown, home: string): unknown {
  // The Cursor User directory is platform-specific (Library on macOS,
  // .config on Linux/CI, APPDATA on Windows); collapse it like $HOME so
  // snapshots are both machine- and platform-independent.
  const cursorUser = (() => {
    switch (process.platform) {
      case 'darwin':
        return join(home, 'Library', 'Application Support', 'Cursor', 'User');
      case 'win32':
        return join(process.env.APPDATA ?? join(home, 'AppData', 'Roaming'), 'Cursor', 'User');
      default:
        return join(home, '.config', 'Cursor', 'User');
    }
  })();
  const cloned = JSON.parse(
    // Most specific first: cursorUser contains home as a prefix, so it must
    // be collapsed before the $HOME replacement runs.
    JSON.stringify(value).split(cursorUser).join('$CURSOR_USER').split(home).join('$HOME'),
  );
  // `partId()` is a process-global counter, so ids depend on the order the
  // adapter happened to walk its source files. Part ids are render keys, not
  // stable identity; renumber them per conversation so snapshots are
  // filesystem-independent while still checking structure and order.
  if (Array.isArray(cloned)) {
    for (const conversation of cloned) renumberPartIds(conversation);
  }
  return cloned;
}

function renumberPartIds(conversation: unknown): void {
  let next = 0;
  const walk = (node: unknown): void => {
    if (Array.isArray(node)) {
      for (const item of node) walk(item);
      return;
    }
    if (!node || typeof node !== 'object') return;
    for (const [key, value] of Object.entries(node as Record<string, unknown>)) {
      if (key === 'id' && typeof value === 'string' && /^p-\d+$/.test(value)) {
        (node as Record<string, unknown>)[key] = `p-${++next}`;
      } else {
        walk(value);
      }
    }
  };
  walk(conversation);
}

function validate(conversations: unknown): asserts conversations is Record<string, any>[] {
  if (!Array.isArray(conversations) || conversations.length === 0) throw new Error('parse returned no conversations');
  for (const conversation of conversations) {
    if (!Number.isInteger(conversation.createdAt)) throw new Error(`createdAt not an integer: ${conversation.createdAt}`);
    if (conversation.updatedAt !== undefined && !Number.isInteger(conversation.updatedAt)) throw new Error('updatedAt not an integer');
    if (!Array.isArray(conversation.messages) || conversation.messages.length === 0) throw new Error(`conversation ${conversation.externalId} has no messages`);
    for (const message of conversation.messages) {
      if (!ROLES.has(message.role)) throw new Error(`unknown role ${message.role}`);
      if (typeof message.content !== 'string') throw new Error('message content is not a string');
      if (message.createdAt !== undefined && message.createdAt !== null && !Number.isInteger(message.createdAt)) throw new Error('message createdAt not an integer');
    }
  }
}

/** First differing line with a little context, for actionable CI failures. */
function firstDifference(expected: string, actual: string): string {
  const e = expected.split('\n');
  const a = actual.split('\n');
  const max = Math.max(e.length, a.length);
  for (let i = 0; i < max; i++) {
    if (e[i] === a[i]) continue;
    const start = Math.max(0, i - 2);
    const block = (lines: string[]) =>
      lines
        .slice(start, i + 3)
        .map((line, offset) => `${String(start + offset + 1).padStart(4)} ${line === undefined ? '<missing>' : line}`)
        .join('\n');
    return `\nfirst difference at line ${i + 1}:\n--- expected\n${block(e)}\n+++ actual\n${block(a)}`;
  }
  return '';
}

async function runAdapter(adapter: string, update: boolean): Promise<string[]> {
  const module = join(adaptersDir, adapter, 'conformance.ts');
  if (!existsSync(module)) return [`${adapter}: missing conformance.ts (every adapter needs fixtures)`];
  const { cases } = (await import(module)) as { cases: ConformanceCase[] };
  if (!cases?.length) return [`${adapter}: conformance.ts exports no cases`];
  const failures: string[] = [];
  for (const testCase of cases) {
    const home = await mkdtemp(join(tmpdir(), `hstry-conformance-${adapter}-`));
    const label = `${adapter}/${testCase.name}`;
    try {
      const path = await testCase.setup(home);
      const detection = testCase.detection ?? 'canonical';
      if (detection !== 'none') {
        const confidence = call(adapter, home, 'detect', path);
        if (typeof confidence !== 'number' || confidence <= 0) throw new Error(`detect did not claim fixture (got ${JSON.stringify(confidence)})`);
      }
      if (detection === 'canonical') {
        const outside = join(home, 'not-a-canonical-root', adapter);
        await mkdir(outside, { recursive: true });
        const claimed = call(adapter, home, 'detect', outside);
        if (claimed !== null) throw new Error(`detect claimed a non-canonical path (got ${JSON.stringify(claimed)})`);
      }
      const conversations = normalize(call(adapter, home, 'parse', path), home);
      validate(conversations);
      testCase.check?.(conversations);
      const expectedPath = join(adaptersDir, adapter, 'conformance', `${testCase.name}.expected.json`);
      const actual = (JSON.stringify(conversations, null, 2) + '\n').replace(/\r\n/g, '\n');
      if (update) {
        await mkdir(join(adaptersDir, adapter, 'conformance'), { recursive: true });
        await writeFile(expectedPath, actual);
      } else if (!existsSync(expectedPath)) {
        throw new Error(`missing expected snapshot ${expectedPath}; review output and run with --update`);
      } else {
        const expected = (await readFile(expectedPath, 'utf8')).replace(/\r\n/g, '\n');
        if (expected !== actual) {
          throw new Error(`parse output differs from ${expectedPath}; inspect, then --update if intended${firstDifference(expected, actual)}`);
        }
      }
      console.log(`ok   ${label}`);
    } catch (error) {
      failures.push(`${label}: ${(error as Error).message}`);
      console.log(`FAIL ${label}`);
    } finally {
      await rm(home, { recursive: true, force: true });
    }
  }
  return failures;
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  const update = args.includes('--update');
  const selected = args.filter(arg => !arg.startsWith('--'));
  const all = (await readdir(adaptersDir, { withFileTypes: true }))
    .filter(entry => entry.isDirectory() && existsSync(join(adaptersDir, entry.name, 'adapter.ts')))
    .map(entry => entry.name)
    .sort();
  const unknown = selected.filter(name => !all.includes(name));
  if (unknown.length) throw new Error(`unknown adapters: ${unknown.join(', ')}`);
  const failures: string[] = [];
  for (const adapter of selected.length ? selected : all) failures.push(...(await runAdapter(adapter, update)));
  if (failures.length) {
    console.error(`\n${failures.length} conformance failure(s):\n  ${failures.join('\n  ')}`);
    process.exit(1);
  }
  console.log(`\nall ${selected.length || all.length} adapters conform`);
}
