# Cooperative search privacy

This is a local discovery opt-out shared with the Pi `pi-private` extension,
not encryption, a shell sandbox or an authorization boundary.

An empty `.pi-private` at a canonical Git root makes that repository's indexed
conversations visible only from the same actual caller repository. Nested repos
are separate scopes. Outside Git, the nearest marked ancestor scopes the folder.
This works after ingestion: current marker state is checked before query limits,
not cached as an ingestion-time decision.

Individual Pi session preferences are stored as 0600 JSON at:

```text
$XDG_STATE_HOME/byteowlz/pi-private/session-visibility/<sha256(native-session-id UTF-8)>.json
```

State defaults to `~/.local/state` when XDG_STATE_HOME is absent or relative.
`{"version":1,"private":true}` restricts discovery to that same native session
ID, including resume; `false` explicitly clears individual/inherited privacy but
never bypasses repo privacy. Missing preferences inherit through native Pi fork
headers when the original `metadata.file` is available. Malformed preferences
hide the session conservatively. Repo association uses the recorded workspace;
repo moves/deletions can break that association. This is not a repo identity registry.

Pi commands `/private repo on|off`, `/private session on|off [session-id]` and
`/private status` manage this without age. The independent `.private` age-sealing
marker does not provide search filtering.

The CLI uses its actual process cwd and the optional `PI_PRIVATE_SESSION_ID` hint
exported by the live Pi extension. Neither `--workspace` nor source/id query
filters establish caller identity. The environment hint is cooperative, spoofable
and inheritable, not a credential. Missing caller context hides protected data;
HTTP/service readers must not infer it from the daemon cwd.

Search applies the policy before FTS/exact/regex/recent limits; normal list/preview,
summary, direct conversation/message/cache/evidence, tag and tree reads also apply
it. Search RPC transports caller scope and returns visibility version 1. The new
client refuses responses from old services; restart/update the service or use
`HSTRY_NO_SERVICE=1` for the direct local path. Raw database maintenance/statistics
remain administrative and are not an isolation boundary.

Both updated binaries/readers must be installed. Other indexers, older processes,
remote peers/replicas and files copied to other hosts do not gain the policy
automatically. Raw files and the database remain readable to their OS owner, and
previously copied text is not erased. No install or service restart is automatic.

Proof: `cargo test -p hstry-core --test privacy` uses synthetic indexed data,
primes a cache before marking, checks every search mode with a tight limit,
direct/anchored/cached reads, lists, caller identity versus query filters,
anonymous scope and same-session resume.
