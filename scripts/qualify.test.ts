import {describe, expect, test} from 'bun:test';
import {mkdtemp, readFile, rm} from 'node:fs/promises';
import {join} from 'node:path';
import {tmpdir} from 'node:os';
import {fileURLToPath} from 'node:url';
import {run, satisfied, semantic} from './qualify.ts';
import {qualificationEnv} from './qualification-process.ts';

describe('qualification cannot manufacture a pass', () => {
  test('fixture commands receive only allowlisted runtime variables and synthetic home', () => {
    const home = join(tmpdir(), 'synthetic-qualification');
    const env = qualificationEnv(home);
    expect(env.HOME).toBe(home);
    expect(env.XDG_CONFIG_HOME).toBe(join(home, '.config'));
    expect(Object.keys(env).some(key => /TOKEN|SECRET|PASSWORD|API_KEY|AUTH|AGENT_CTX|PI_SESSION/.test(key))).toBe(false);
  });
  test('every required stage must actually pass', () => {
    expect(satisfied([])).toBe(false);
    expect(satisfied([{status:'passed'}, {status:'not-run'}])).toBe(false);
    expect(satisfied([{status:'passed'}, {status:'unsupported'}])).toBe(false);
    expect(satisfied([{status:'passed'}, {status:'failed'}])).toBe(false);
    expect(satisfied([{status:'passed'}, {status:'passed'}])).toBe(true);
  });
  test('a failing child is not accepted because it emitted success-shaped JSON', () => {
    expect(() => run([process.execPath, '-e', 'console.log(JSON.stringify({ok:true})); process.exit(7)'], {}, tmpdir())).toThrow('exited 7');
  });
  test('semantic comparison detects lost text, roles and tool associations', () => {
    const c = [{externalId:'fixture', createdAt:1, messages:[{
      role:'assistant' as const, content:'unchanged', parts:[{
        id:'p-1', type:'tool_call' as const, toolCallId:'call-1', name:'read', input:{path:'fixture'},
      }],
    }]}];
    const changed = structuredClone(c);
    changed[0].messages[0].parts[0].toolCallId = 'call-2';
    expect(semantic(c)).not.toEqual(semantic(changed));
    const text = structuredClone(c);
    text[0].messages[0].content = '';
    expect(semantic(c)).not.toEqual(semantic(text));
  });
  test('strict mode writes the blockers then exits nonzero, without touching an existing report', async () => {
    const home = await mkdtemp(join(tmpdir(), 'hstry-proof-test-'));
    try {
      const report = join(home, 'proof.json');
      const args = [process.execPath, fileURLToPath(new URL('./qualify.ts', import.meta.url)),
        'pi', '--require-native', '--report', report];
      const result = Bun.spawnSync(args, {timeout: 90_000, maxBuffer: 4 * 1024 * 1024});
      expect(result.exitCode).not.toBe(0);
      const raw = await readFile(report, 'utf8');
      const proof = JSON.parse(raw);
      expect(proof.complete).toBe(false);
      expect(proof.results.every((row: {adapter: string}) => row.adapter === 'pi')).toBe(true);
      expect(proof.native.find((row: {adapter: string}) => row.adapter === 'claude-code').checks.continuation.status).toBe('not-run');
      const second = Bun.spawnSync(args, {timeout: 90_000, maxBuffer: 4 * 1024 * 1024});
      expect(second.exitCode).not.toBe(0);
      expect(await readFile(report, 'utf8')).toBe(raw);
    } finally {
      await rm(home, {recursive: true, force: true});
    }
  }, 180_000);
  test('unknown adapters and missing report arguments cannot silently select a subset', () => {
    for (const args of [['unknown-adapter'], ['--report'], ['--ignore-failures']]) {
      const result = Bun.spawnSync([process.execPath, fileURLToPath(new URL('./qualify.ts', import.meta.url)), ...args]);
      expect(result.exitCode).not.toBe(0);
    }
  });
});
