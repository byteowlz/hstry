# Decision-model session recall

`hstry find` answers a different question than `hstry search`. Search answers
"where do these words appear"; find answers "which session is the one where I did
X". The second needs a judgement about a whole session, not a keyword match.

```
lexical recall (existing BM25/needle machinery)
  -> candidate sessions (bounded)
  -> one session card per candidate (title, workspace, harness, date, snippets)
  -> one typed decision per card (TypeSafe System One)
  -> sessions ordered by calibrated match probability
```

The same contract is implemented in `pi-history-search` (`HistorySearch` with
`decide` on), so a pi agent and a shell get the same ranking from the same wire.

## Wire

`POST {endpoint}/v1/systemone`, bearer token when configured. This is the
TypeSafe System One shape, which both hosted Jev and local dcsnmkr engines
(`vllm-sr/d3-lite`, EG2) speak, so the endpoint is configuration rather than a
vendor SDK. The model id is sent verbatim: a server rejects an id it does not
serve instead of silently routing to something else.

State and questions, in this order (order is model input):

```json
{"model": "<id>",
 "state": {
   "query": "<the user's description, verbatim>",
   "session": {"title": "...", "harness": "pi", "workspace": "...", "updated": "2026-10-30"},
   "snippets": ["<opener>", "<term-dense evidence>", "..."]},
 "questions": {
   "matches": {"type": "noul", "instructions": "This conversation is the one where the user did what the query describes."},
   "strength": {"type": "score", "instructions": "How much of the query does this conversation actually evidence?",
                "criteria": ["nothing in it matches the query", "only a shared keyword or name",
                             "a related topic, but a different task", "mostly the same task, some details differ",
                             "exactly the described work"]},
   "evidence": {"type": "choice", "instructions": "Which snippet is the strongest evidence for the match?",
                "criteria": {"s0": "snippet 0", "s1": "snippet 1", "s2": "snippet 2", "none": "no snippet is evidence"}}}}
```

The instructions and the five-level rubric are constants, not per-call text:
recalibrating per query would make the probabilities incomparable between runs.
`hstry find` and `pi-history-search` share them verbatim.

Answer handling:

- `matches.noul` is the probability this is the session. It orders results and is
  compared with `min_probability`.
- `strength.score` (0..4) breaks ties between equal probabilities.
- `evidence.choice` picks which snippet to show (`sN`, or `none` for an abstention).
- A response without `matches` is an error, never an implicit zero.

## Configuration

```toml
[decision]
enabled = true
endpoint = "http://100.64.0.9:8010"   # local dcsnmkr, or a Jev-compatible service
model = ""                            # empty: discover once from GET /v1/models
token = "env:HSTRY_DECISION_TOKEN"    # or "file:/path", or a literal
timeout_ms = 20000
candidates = 12                       # sessions scored per recall (1..64)
snippets = 3                          # evidence snippets per card (1..8)
snippet_chars = 300                   # per snippet (80..2000)
min_probability = 0.2                 # report threshold
concurrency = 4                       # servers that serialize inference ignore it
```

`HSTRY_DECISION_ENDPOINT` and `HSTRY_DECISION_TOKEN` override the file. Tokens are
never written to output; the reports name the model and endpoint, not the secret.

## CLI

```sh
hstry find "the session where we worked out why Cortex kills Ghostty when a plist loads"
hstry find "..." --min-probability 0.5 --candidates 20
hstry find "..." --no-decide                 # lexical baseline for comparison
hstry find "..." --endpoint http://127.0.0.1:8010 --json
hstry resume --search "the session where ..." --decide --agent pi
```

Human output shows probability, strength, the chosen snippet and both follow-up
commands (`show --message-idx`, `resume`). JSON keeps the same fields plus
`attempts`, `warnings`, `below_threshold` and `candidates_considered`.

`--decide` on `resume` replaces the old substring filter over titles and first
messages with the same ranking, and shows probabilities in the picker.

## Degradation and honest limits

- Decision disabled, unconfigured, unreachable, unauthorized or timed out: lexical
  order is kept, `degraded = true`, and a warning names the failure. It never
  fails closed and never invents a zero.
- One probe request runs before the batch, so an auth or connection failure costs
  one timeout instead of `candidates` of them.
- If no session reaches `min_probability`, the best candidate is still reported
  (with a warning). A report must not read as "this session does not exist".
- Duplicate candidates are skipped before scoring: resumed copies of one
  conversation share a title and evidence, and an identical card cannot produce a
  different verdict. The best-ranked copy represents them.
- **Lexical recall bounds what the model can see.** A session that shares no term
  with the description never becomes a candidate, and the warning says so.
  FTS5 `AND` needs every term inside one message, so a long memory phrase is
  reduced to its five rarest indexed terms (document frequency from the FTS
  index, rarest first), then widened to an OR of the same terms before the
  full-phrase discovery scan is paid for.
- Probabilities are the model's own. They are not calibrated against this
  corpus, and they are not comparable across different engines, model ids or
  question wording. Thresholds are starting points, not truth.
- Decisions rank evidence. They never authorize an action.

## Verification

`cargo test -p hstry-core decision` covers request ordering, verdict parsing,
ranking, threshold behaviour, token sources, a mock HTTP server asserting the
posted path/bearer/body, and unreachable endpoints.

Measured against local `vllm-sr/d3-lite` (dcsnmkr on an RTX 4090, 2026-11-09)
with a planted true session among five distractors: true session `matches = 0.75`,
all distractors `0.02-0.05`; per-card latency 0.31-0.44 s including the network
hop; a real two-candidate recall finished in ~1.1 s end to end.
