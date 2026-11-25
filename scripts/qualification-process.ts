import {adapterEnv} from '../adapters/conformance.ts';

/** Fixture-only environment: never inherit provider keys or live session scope. */
export function qualificationEnv(home: string): Record<string, string> {
  const inherited = adapterEnv(home);
  const allowed = /^(PATH|SystemRoot|SYSTEMROOT|SystemDrive|WINDIR|COMSPEC|PATHEXT|TEMP|TMP|TMPDIR|LANG|LC_ALL|TZ|HOME|USERPROFILE|XDG_CONFIG_HOME|XDG_DATA_HOME|XDG_STATE_HOME|XDG_CACHE_HOME)$/;
  const env = Object.fromEntries(Object.entries(inherited).filter(([key]) => allowed.test(key)));
  return {...env, HSTRY_NO_SERVICE: '1', HSTRY_NO_API: '1', NO_COLOR: '1'};
}

/** A timeout, crash or nonzero exit is always a failed operation. */
export function run(command: string[], env: Record<string, string>, cwd: string): string {
  const result = Bun.spawnSync(command, {
    env, cwd, timeout: 30_000, maxBuffer: 32 * 1024 * 1024,
  });
  if (!result.success) throw new Error(`command ${command[0]} exited ${result.exitCode}: ${result.stderr.toString().slice(-1000)}`);
  return result.stdout.toString();
}
