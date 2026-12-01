# Coding-agent qualification

Parser conformance is necessary but not end-to-end compatibility. A successful
launcher stub or a file parsed by the same adapter that wrote it is not native
resume proof.

## Run the gates

```sh
just check-all
just qualify-adapters /path/to/new-adapter-report.json
just qualify /path/to/new-full-report.json
```

Both qualification commands build the real CLI, install the locked Pi SDK test
dependencies, test the gate itself, and run every adapter's conformance fixture
through an isolated HOME/config/database. Reports refuse overwrites. To inspect
one adapter while fixing it:

```sh
bun scripts/qualify.ts pi --require-native --report /path/to/new-report.json
```

The runner checks the committed parse snapshot, then exercises actual Rust CLI
import, normalized text/role/part fidelity, timestamp fidelity, exact search,
character-anchored bounded reads, idempotent reimport with stable message IDs,
repeated source sync, and retained reads after the original source is retired.
Text and timestamp checks are independent: one mismatch does not hide the other.
A source failure leaves dependent checks `not-run` rather than green.

These are synthetic fixture checks, not a claim of production ingestion freshness
or lossless preservation of original bytes, attachments, or every native branch.
Exported conversations carry verbatim parsed text (`source_content`); originals
ingested before that column existed keep their projected text until re-imported.
Those remain separate qualification obligations.

## Native proof

Each report also executes the pinned Pi/Pi Durable 1.1.0 SDK tests, SQLite
persistence proof, and real hstry CLI interoperability proof. These exercise the
owner SDKs, including offline continuation through a faux provider and absence of
historical tool replay. They do not qualify a different installed Pi version or a
live provider.

Claude Code, Codex, OpenCode, Gemini CLI and OMP native reopen/continuation remain
explicit `not-run` obligations until destination-native probes exist. Unsupported
or missing proof is never treated as success. A subset run cannot declare full
adapter coverage.

- `qualify-adapters` fails on any adapter obligation that is not `passed`.
- `qualify` additionally fails on missing or failed native proof. It is expected
  to remain red while those obligations are unresolved.
- `complete` requires all adapters, all adapter stages and all native stages to
  pass. It is stricter than the exit status of a selected adapter-only run.

## Receipts and CI

JSON records each adapter/fixture/stage status (`passed`, `failed`, `unsupported`,
`not-run`), failure details, actual SDK versions, source revision and dirty state,
CLI binary hash, runner hash, SDK lock hash, runtime and platform. Reports are
local evidence, not authorization or signed attestations. Re-run on the intended
commit and platform; never promote historical receipts into current success.

The manually triggered `Coding-agent qualification` workflow runs independently
on Linux, macOS and Windows and uploads the report even when the strict gate is
red. Existing fast CI retains parser conformance; qualification is a separate,
stronger gate. No live model calls or production service/data changes are part of
this runner.
