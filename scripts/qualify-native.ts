// Native proof is version-scoped and executed afresh. Parser round-trips and
// launcher stubs never count as destination-native evidence.
import assert from 'node:assert/strict';
import {mkdtemp, readFile, rm} from 'node:fs/promises';
import {join} from 'node:path';
import {tmpdir} from 'node:os';
import type {Check} from './qualify.ts';
import {qualificationEnv, run} from './qualification-process.ts';

export const nativeTargets = ['pi', 'pi-durable', 'claude-code', 'codex', 'opencode', 'gemini-cli', 'omp'];

async function pinnedSdkProof(repository: string, binary: string, env: Record<string, string>) {
  const sdkDir = join(repository, 'adapters', 'pi-durable');
  const test = Bun.spawnSync([process.execPath, 'test'], {cwd: sdkDir, env, timeout: 60_000});
  const log = test.stdout.toString() + test.stderr.toString();
  assert.ok(test.success && /8 pass/.test(log) && /0 fail/.test(log), 'pinned Pi/Pi Durable SDK tests did not all execute successfully');
  run(['node', 'sqlite-proof.ts'], env, sdkDir);
  run([process.execPath, 'cli-proof.ts'], {...env, HSTRY_BIN: binary}, sdkDir);
  for (const name of ['pi-coding-agent', 'pi-durable']) {
    const installed = JSON.parse(await readFile(join(sdkDir, 'node_modules', '@earendil-works', name, 'package.json'), 'utf8'));
    assert.equal(installed.version, '1.1.0', 'native proof must run the pinned SDK version');
  }
}

export async function qualifyNative(repository: string, binary: string) {
  const native = nativeTargets.map(adapter => ({adapter, version: null as string | null, checks: {
    reopen: {status: 'not-run', detail: 'requires a version-pinned destination-native probe'} as Check,
    continuation: {status: 'not-run', detail: 'requires a safe native continuation probe; live provider calls are not implicit'} as Check,
  }}));
  const sdkProof = native.filter(r => r.adapter === 'pi' || r.adapter === 'pi-durable');
  const home = await mkdtemp(join(tmpdir(), 'hstry-native-qualification-'));
  try {
    await pinnedSdkProof(repository, binary, qualificationEnv(home));
    for (const row of sdkProof) {
      row.version = '1.1.0';
      row.checks.reopen = {status: 'passed', detail: 'pinned owner SDK, golden corpus, SQLite reopen and real CLI proof'};
      row.checks.continuation = {status: 'passed', detail: 'offline faux-provider continuation; zero replay of historical tools; not a live provider or installed CLI claim'};
    }
  } catch (error) {
    for (const row of sdkProof) {
      row.checks.reopen = {status: 'failed', detail: String(error).split(home).join('<fixture>').split(repository).join('<repo>').slice(0, 1000)};
      row.checks.continuation = {status: 'not-run', detail: 'native proof dependency failed'};
    }
  } finally {
    await rm(home, {recursive: true, force: true});
  }
  return native;
}
