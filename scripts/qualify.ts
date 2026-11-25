#!/usr/bin/env bun
// Real CLI qualification of every adapter fixture. Native compatibility is a
// separate obligation: a parser round-trip must never satisfy it implicitly.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {mkdtemp, readdir, readFile, rename, rm, writeFile} from 'node:fs/promises';
import {isAbsolute, join, relative, resolve, sep} from 'node:path';
import {tmpdir} from 'node:os';
import {normalize, type ConformanceCase} from '../adapters/conformance.ts';
import type {Conversation} from '../adapters/types/index.ts';
import {qualifyNative} from './qualify-native.ts';
import {qualificationEnv, run} from './qualification-process.ts';
export {run} from './qualification-process.ts';

export type Status = 'passed' | 'failed' | 'not-run' | 'unsupported';
export interface Check {status: Status; detail?: string}
export interface CaseReport {adapter: string; fixture: string; adapterVersion?: string; checks: Record<string, Check>}
const stages = ['fixture', 'detect', 'import', 'text-role-parts', 'exact-search',
  'timestamp-fidelity', 'anchored-read', 'reimport-idempotence', 'sync-idempotence', 'retained-read'] as const;

export function satisfied(checks: Check[]): boolean {
  return checks.length > 0 && checks.every(check => check.status === 'passed');
}
function envelope(raw: string): any {
  const value = JSON.parse(raw);
  assert.equal(value.ok, true, JSON.stringify(value.error));
  assert.equal(value.error ?? null, null, JSON.stringify(value.error));
  assert.notEqual(value.result, null, 'successful exit without a result');
  return value.result;
}
// Stable semantic comparison, excluding DB-generated counters and display ids.
// Attachments/branch state/native execution are deliberately NOT implied by it.
export function semantic(conversations: Conversation[]): unknown {
  return conversations.map(c => ({
    externalId: c.externalId ?? null,
    messages: c.messages.map(m => ({role: m.role, content: m.content, parts: m.parts ?? []})),
  })).sort((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)));
}
function redact(text: string, home: string): string {
  return text.split(home).join('<fixture>').split(resolve(import.meta.dir, '..')).join('<repo>');
}

async function qualifyCase(binary: string, adapter: string, testCase: ConformanceCase): Promise<CaseReport> {
  const repository = resolve(import.meta.dir, '..');
  const home = await mkdtemp(join(tmpdir(), 'hstry-qualification-'));
  // Start with only execution necessities, not provider keys or live session hints.
  const env = qualificationEnv(home);
  const report: CaseReport = {adapter, fixture: testCase.name, checks: {}};
  for (const stage of stages) report.checks[stage] = {status: 'not-run'};
  let stage: string = 'fixture';
  const passed = () => { report.checks[stage] = {status: 'passed'}; };
  try {
    const path = await testCase.setup(home);
    const adapterFile = join(repository, 'adapters', adapter, 'adapter.ts');
    const callAdapter = (method: string) => JSON.parse(run([process.execPath, adapterFile], {
      ...env, HSTRY_REQUEST: JSON.stringify({method, params: {path, opts: {}}}),
    }, home));
    report.adapterVersion = callAdapter('info').version;
    const parsed: Conversation[] = callAdapter('parse');
    const expectedFile = join(repository, 'adapters', adapter, 'conformance', `${testCase.name}.expected.json`);
    assert.deepEqual(normalize(parsed, home), JSON.parse(await readFile(expectedFile, 'utf8')));
    testCase.check?.(parsed);
    assert.ok(parsed.length > 0);
    passed();
    stage = 'detect';
    if (testCase.detection === 'none') {
      report.checks[stage] = {status: 'unsupported', detail: 'fixture explicitly import-only'};
    } else {
      assert.ok(callAdapter('detect') > 0, 'detect must claim its own fixture');
      passed();
    }
    const config = join(home, 'config.toml');
    await writeFile(config, `database = ${JSON.stringify(join(home, 'history.db'))}\nadapter_paths = [${JSON.stringify(join(repository, 'adapters'))}]\njs_runtime = "bun"\n[service]\nenabled = false\n[decision]\nenabled = false\n`);
    const cli = (...args: string[]) => envelope(run([binary, '--config', config, ...args, '--json'], env, home));
    const source = 'qualification';
    stage = 'import';
    const imported = cli('import', path, '--adapter', adapter, '--source-id', source);
    assert.equal(imported.conversations, parsed.length);
    passed();
    const exported = (): Conversation[] => {
      const result = cli('export', '--format', 'json', '--source', source);
      assert.equal(typeof result.content, 'string');
      return JSON.parse(result.content);
    };
    stage = 'text-role-parts';
    const original = exported();
    try {
      assert.deepEqual(normalize(semantic(original), home), normalize(semantic(parsed), home));
      passed();
    } catch (error) {
      report.checks[stage] = {status: 'failed', detail: redact(String(error), home).slice(0, 1500)};
    }
    // Precision is an independent obligation. Do not round the expected values
    // down to match the database and call a lossy round-trip successful.
    stage = 'timestamp-fidelity';
    try {
      const times = (rows: Conversation[]) => rows.map(c => ({id: c.externalId,
        createdAt: c.createdAt, updatedAt: c.updatedAt ?? null,
        messages: c.messages.map(m => m.createdAt ?? null),
      })).sort((a, b) => String(a.id).localeCompare(String(b.id)));
      assert.deepEqual(times(original), times(parsed));
      passed();
    } catch (error) {
      report.checks[stage] = {status: 'failed', detail: redact(String(error), home).slice(0, 1500)};
    }
    const candidate = parsed.flatMap(c => c.messages).find(m => /[A-Za-z]{4,}/.test(m.content));
    assert.ok(candidate, 'fixture must include searchable evidence');
    const needle = candidate.content.match(/[A-Za-z]{4,}/)![0];
    stage = 'exact-search';
    const searched = cli('search', needle, '--mode', 'exact', '--source', source, '--include-system', '--limit', '1', '--max-chars', '8000');
    assert.ok(searched.hits.length > 0);
    const hit = searched.hits[0];
    assert.equal(hit.source_id ?? hit.provenance?.source, source);
    passed();
    stage = 'anchored-read';
    const readArgs = ['read', hit.conversation_id, '--message-idx', String(hit.message_idx), '--field', 'content', '--offset-chars', String(hit.match_position), '--max-chars', '8000'];
    const page = cli(...readArgs);
    assert.ok(page.records[0].text.startsWith(needle), 'search character anchor must lead to matching source text');
    const anchor = page.records[0].message_id;
    passed();
    const baseline = normalize(semantic(original), home);
    stage = 'reimport-idempotence';
    cli('import', path, '--adapter', adapter, '--source-id', source);
    assert.deepEqual(normalize(semantic(exported()), home), baseline);
    const reread = cli(...readArgs);
    assert.equal(reread.records[0].message_id, anchor, 'reimport must preserve the message identity');
    passed();
    stage = 'sync-idempotence';
    // A zero exit alone is not enough: sync can report a failed source.
    const synced = cli('sync', '--source', source);
    assert.equal(synced.sources.length, 1, 'sync must account for the requested source');
    assert.deepEqual(normalize(semantic(exported()), home), baseline);
    passed();
    stage = 'retained-read';
    // Retire the source, never the archive: this proves indexed text survives
    // removal of the original, not that source bytes/media are losslessly saved.
    const relativeSource = relative(home, path);
    assert.ok(relativeSource && !isAbsolute(relativeSource)
      && relativeSource !== '..' && !relativeSource.startsWith(`..${sep}`));
    await rename(path, `${path}.retired`);
    assert.deepEqual(normalize(semantic(exported()), home), baseline);
    assert.equal(cli(...readArgs).records[0].message_id, anchor);
    passed();
  } catch (error) {
    report.checks[stage] = {status: 'failed', detail: redact(String(error), home).slice(0, 1500)};
  } finally {
    await rm(home, {recursive: true, force: true});
  }
  return report;
}

function qualificationOptions(args: string[]) {
  const nativeRequired = args.includes('--require-native');
  const outIndex = args.indexOf('--report');
  const output = outIndex < 0 ? undefined : args[outIndex + 1];
  if (outIndex >= 0 && (!output || output.startsWith('--'))) throw new Error('--report requires a new output path');
  for (const arg of args.filter(a => a.startsWith('--'))) {
    assert.ok(['--report', '--require-native'].includes(arg), `unknown option ${arg}`);
  }
  assert.ok(args.filter(a => a === '--report').length <= 1, 'only one --report is allowed');
  const selected = args.filter((a, i) => !a.startsWith('--') && (outIndex < 0 || i !== outIndex + 1));
  return {nativeRequired, output, selected};
}

async function availableAdapters(repository: string): Promise<string[]> {
  const adapters = (await readdir(join(repository, 'adapters'), {withFileTypes: true})).filter(d => d.isDirectory());
  const available: string[] = [];
  for (const dir of adapters) {
    if (await Bun.file(join(repository, 'adapters', dir.name, 'adapter.ts')).exists()) available.push(dir.name);
  }
  return available;
}

async function qualifyFixtures(binary: string, repository: string, adapters: string[]): Promise<CaseReport[]> {
  const results: CaseReport[] = [];
  for (const adapter of adapters.sort()) {
    const module = await import(join(repository, 'adapters', adapter, 'conformance.ts'));
    assert.ok(module.cases?.length, `${adapter} has no fixture coverage`);
    for (const fixture of module.cases as ConformanceCase[]) {
      const result = await qualifyCase(binary, adapter, fixture);
      results.push(result);
      const failed = Object.entries(result.checks).filter(([, c]) => c.status !== 'passed');
      console.log(`${failed.length ? 'INCOMPLETE' : 'PASS'} ${adapter}/${fixture.name}${failed.length ? ` ${JSON.stringify(failed)}` : ''}`);
    }
  }
  return results;
}

async function main() {
  const {nativeRequired, output, selected} = qualificationOptions(process.argv.slice(2));
  if (output && await Bun.file(output).exists()) throw new Error('refusing to overwrite an existing qualification report');
  const repository = resolve(import.meta.dir, '..');
  const binary = resolve(process.env.HSTRY_BIN ?? join(repository, 'target', 'debug', process.platform === 'win32' ? 'hstry.exe' : 'hstry'));
  const available = await availableAdapters(repository);
  for (const name of selected) assert.ok(available.includes(name), `unknown adapter ${name}`);
  const results = await qualifyFixtures(binary, repository, selected.length ? selected : available);
  const native = await qualifyNative(repository, binary);
  const adaptersPassed = results.length > 0 && results.every(r => satisfied(Object.values(r.checks)));
  const nativePassed = native.every(r => satisfied(Object.values(r.checks)));
  const report = {
    schemaVersion: 1,
    generatedAt: new Date().toISOString(),
    revision: run(['git', 'rev-parse', 'HEAD'], process.env as Record<string, string>, repository).trim(),
    dirty: !!run(['git', 'status', '--porcelain'], process.env as Record<string, string>, repository).trim(),
    binarySha256: createHash('sha256').update(new Uint8Array(await Bun.file(binary).arrayBuffer())).digest('hex'),
    runnerSha256: createHash('sha256').update(await readFile(new URL(import.meta.url))).digest('hex'),
    sdkLockSha256: createHash('sha256').update(await readFile(join(repository, 'adapters/pi-durable/bun.lock'))).digest('hex'),
    bunVersion: Bun.version, platform: process.platform, arch: process.arch,
    scope: 'synthetic adapter-to-CLI qualification, not production freshness or lossless raw/media archival',
    adapterCoverageComplete: new Set(results.map(r => r.adapter)).size === available.length,
    adaptersPassed, nativePassed,
    complete: new Set(results.map(r => r.adapter)).size === available.length && adaptersPassed && nativePassed,
    results, native,
  };
  if (output) await writeFile(output, `${JSON.stringify(report, null, 2)}\n`, {flag: 'wx'});
  console.log(JSON.stringify({adapters: new Set(results.map(r => r.adapter)).size, cases: results.length,
    adaptersPassed, nativePassed, complete: report.complete}));
  if (!adaptersPassed || (nativeRequired && !nativePassed)) process.exitCode = 1;
}
if (import.meta.main) await main();
