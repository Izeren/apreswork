# Swarm review gate

Per-file agentic code review with a committed ledger and a pull request gate. This
document describes the mechanism as implemented by `scripts/swarm/ledger.py`,
`.quality/gate.json`, `.quality/ledger.json` and the `Swarm review gate` step in
`.github/workflows/ci.yml`. The agents that do the reviewing and the `/swarm-review` skill that
drives them are defined outside this repository, in the owner's agent rules repo. A
clone without them can still run the gate; set `mode` in `.quality/gate.json` to
anything other than `enforce` to make it advisory.

## 1. Purpose

Every in-scope source file (`src/**` TypeScript and Svelte, `src-tauri/src/**` Rust,
production and test alike) must be reviewed at exactly the content of the pull request head, and
every finding raised on it must be settled. The contract is deliberately binary: **a
reviewed file has zero open findings.** A finding is fixed, or it is a false positive
that somebody other than its author agreed to. There is no third outcome — no "real but
out of scope", no "tracked as debt", no severity that is allowed to stand — so nothing
needs scoring, ratcheting or baselining.

The gate is a guardrail that reminds models of the rules, not a security boundary. Any
agent could forge a ledger entry; no design effort is spent preventing that.

## 2. Roles

| role | who | tier | in flight | does |
|---|---|---|---|---|
| finder | `code-smell-nitpicker`, `doc-slop-reviewer`, `test-param-enforcer` | graduate | 30 | reviews one file, logs its own findings |
| session | the implementing session | — | — | fixes or rejects every finding |
| verifier | `middle-swarm-verifier`; `senior-swarm-verifier` when escalated | middle / senior | 3 / 1 | rules on the session's rejections |
| judge | `judge` | middle-2 | 1 | hears one appeal per round |

Finders are read-only on reviewed code. Each first runs `ledger.py known` for the upheld
rejections on its file, then writes its findings as JSON and hands them to
`ledger.py log`; its chat reply is the script's one output line. Findings never travel
through chat: the session reads payloads only to fix what they describe, and never edits
one.

A round gives each finder a maximum of five looks at a file (`max_looks`). A new
agent does each look, and all the looks come before the first fix. `known` gives a
look the findings of the earlier looks of the round, and the look reports only new
findings. `log` merges the looks into the one payload of the finder. The looks of a
finder on a file stop when a look adds no finding. The script decides who looks again
(`ledger.py looks`); the session starts one agent for each line that it prints. A
finder has no memory of an earlier round or of the findings that a session fixed.

## 3. State model

| status | written by | lives in | meaning |
|---|---|---|---|
| `unverified` | `ledger.py log` | `.swarm/*.unverified` | a finder raised it; nobody has ruled |
| `fixed` | the session | payload | the session changed the code |
| `rejected` | the session | payload | the session's claim that it is a false positive; unruled |
| `rejected` | a verifier, or the judge on appeal | **the ledger** | the claim was upheld; permanent |
| `deferred` | the session, in the last round only | **the ledger** | the session agrees, the finding is not MAJOR, and no round is left for a fix; open again in the next review of the file |

- A `fixed` finding is never verified by an agent. The next finder run is the
  verification: a fix that did not land comes back as a fresh finding at the new blob.
- A denied rejection reverts to `unverified` and keeps both arguments in `prior[]`, so
  an appeal puts the disagreement in front of the judge intact.
- A session can never turn its own argument into a permanent record: `resolve` has no
  path to the ledger's `findings` (it writes `proposals` only, §9), and `rule` cannot
  mark anything fixed.
- A `deferred` finding is postponed, not settled. `resolve --defer` refuses a MAJOR
  finding and a file that has a round left. No verifier rules on the finding, because
  the session does not claim that it is false. While the content of the file does not
  change, the finding blocks nothing: the file is recorded and the gate passes. When
  the content changes, the first look of the next review (`log`) puts the finding
  into the payload of its finder as `unverified`, with the same id and no `lines`.
  The session then fixes it or rejects it against the current source. The ledger
  entry stays until the finding is fixed or a verifier upholds its rejection. No
  command drops it or marks it `STALE`, and `record` refuses the file while an entry
  is from other content.

Rejecting is deliberately the expensive path. A fix answers a finding by itself; a
rejection retires one with no line of code changing — the one move that can be wrong and
still look like progress — so it is ruled on before the review of the file is recorded. In
the first repo-wide sweep under a deferred model, a fifth of the standing rejections
conceded the finding was real and rejected it on scope, which is why "out of scope" and
"tracked as debt" are not rejections at all.

## 4. Findings

```json
{"id": "6f8d2c11-8a4e-4e1b-9a77-2f0b5c3d9e10", "symbol": "resize_chunk",
 "lines": [[112, 118]], "look": 1,
 "severity": "MAJOR", "count": 1, "summary": "RULE(agent): \"…\" — …",
 "fix": "route the write through sync_task_pinned", "status": "unverified"}
```

- `id` is a UUID4 minted by `log`. It lets one agent name a finding that another reads
  for itself (`ledger.py show --id`) instead of restating it.
- `symbol` is the anchor: the innermost named item containing the finding, or the
  literal `<file>` for a file-scope finding (markup and `<style>` blocks in `.svelte`
  files sit inside no named item). The symbol stays correct after an edit.
- `lines` is required: one `[first, last]` range for each site, 1-based and inclusive.
  `log` refuses a finding with no range, or with a range after the last line. The
  ranges are true for the blob of the payload only. The script uses them to find a
  repeat between looks, and the session uses them until its first edit.
- `look` is the look that found the finding, written by `log`.
- `severity` is `MAJOR` or `MINOR`; anything else normalises to `MINOR`. For
  `test-param-enforcer`, a finding naming `tests [a, b, c]` is re-graded by count: three
  or more merged tests is `MAJOR`, two is `MINOR`. Severity ranks findings for whoever
  fixes them; it never decides whether one counts.
- `count` says at how many sites one rule is violated; informational.
- `summary` names its source: `RULE(agent): "…"` for the finder's own rule,
  `RULE(<file> §<section>): "…"` for a project rule, or `NO RULE: …` when no rule
  applies. A `NO RULE` finding is legitimate: it is a suggestion for a new rule.
  `log` refuses a finding whose `summary` starts with neither `RULE(…):` nor
  `NO RULE`, and the error tells the finder the correct form. All other text
  (`ORIGINAL`, and the `GROUP` or `ROWS` text of `test-param-enforcer`) comes after
  the citation. A citation after other text is easy to count wrong.
- `basis` is computed by `log` from `summary`: `rule` or `none` (`NO RULE`). A payload
  from before the refusal can have `uncited` (neither form), which counts as no rule
  cited.

Payloads live in gitignored `.swarm/` as
`<agent>.<path with '/' replaced by '__'>.<unverified|verified>`; `.verified` means only
"this finder found nothing at blob X". A payload is the merged result of all the looks
of one finder in one round. It also carries `round`, `looks` (how many looks are in
it), `open` (one more look is owed), and `repeats` (the findings that `log` dropped).

**How `log` merges a look.** A `log` call is one more look if the finder has an open
payload at the same blob that the session did not mark. If not, the call starts a
round. A finding of a later look is a repeat if an earlier finding of the payload
quotes the same rule and each site of the new finding overlaps a site of the earlier
one. `log` drops a repeat and keeps a short record of it in `repeats`. A finding with
one new site, with a different rule, or with no rule is new. The look sets `open` if
it added a finding and a look remains. `log` refuses a call when the finder has a
payload at the same blob that is not open: one more run would replace findings that
nobody addressed.

`.swarm/history.json` is local state for one working copy, written under a lock:

```json
{"rounds": {"src/lib/utils.ts": {"doc-slop-reviewer": 2, "code-smell-nitpicker": 2}},
 "fixed":  {"src/lib/utils.ts": {"<finding id>": {
     "agent": "doc-slop-reviewer", "round": 1, "symbol": "formatSpan",
     "summary": "…", "fix": "…", "at": "…"}}},
 "escalated": {"src/lib/utils.ts": "2026-08-06T09:31:02+00:00"},
 "asked": {"src/lib/utils.ts": {"doc-slop-reviewer": {"key": "<blob>:2", "tries": 1}}}}
```

- `asked` counts how often `looks` printed a look that no agent logged yet. `log`
  removes the count of its finder. After 3 tries `status` gives the file to the owner.
  `reset-rounds` and `record` remove the counts of a file.
- `escalated` marks a file that the session gave to the owner in the last round
  (`ledger.py escalate`). `reset-rounds` removes the mark.
- `rounds` counts the rounds per file and per agent since the file was last recorded.
  A later look of the same round does not count. `log` refuses a round past
  `max_rounds`. `record` resets the count of each file that it records.
- `fixed` keeps each finding that the session marked `fixed`, word for word. A payload
  with no rejection is deleted and a session context is compacted, so this is the only
  place where the text of an earlier finding stays. `record` does not remove it,
  because a later review of the same file can contradict it. Only the session reads it
  (`ledger.py history`). A finder never reads it.

## 5. Ledger — `.quality/ledger.json`

The whole durable record, tracked, and staged with every commit that changes it. Five
keys per file; `proposals`, `resolved`, and `deferred` are absent when the file has
none:

```json
{"src/lib/utils.ts": {
   "blob": "16f99efe8174025691724e67fb8d7b0d17579edd",
   "findings": {
     "6f8d2c11-8a4e-4e1b-9a77-2f0b5c3d9e10": {
       "agent": "doc-slop-reviewer", "symbol": "formatSpan", "severity": "MINOR",
       "summary": "…", "session_reason": "…", "verifier_reason": "…",
       "verifier": "middle-swarm-verifier", "at": "2026-08-06T09:31:02+00:00",
       "blob": "16f99efe8174025691724e67fb8d7b0d17579edd",
       "contradicts": {"id": "…", "agent": "code-smell-nitpicker", "round": 1,
                       "symbol": "formatSpan", "summary": "…", "fix": "…", "at": "…"},
       "rule": "optional: a rule the owner should codify"}},
   "proposals": {
     "0b1c…": {"agent": "code-smell-nitpicker", "symbol": "seed", "severity": "MINOR",
               "summary": "NO RULE: …", "fix": "…", "basis": "none",
               "outcome": "fixed", "trail": ["rejected", "denied", "fixed"], "at": "…",
               "rule": "optional: the rule a verifier wrote", "verifier": "…",
               "verifier_reason": "…"}},
   "deferred": {
     "7c2e…": {"agent": "doc-slop-reviewer", "symbol": "formatSpan",
               "severity": "MINOR", "summary": "…", "fix": "…", "at": "…",
               "blob": "16f99efe8174025691724e67fb8d7b0d17579edd"}},
   "resolved": 12}}
```

- `blob` is the git blob every finder in the file's set agreed it reviewed, and it is
  the entire freshness mechanism. Any difference from the index blob is an unreviewed
  file; there is no tolerance band and no timestamp.
- `findings` holds upheld rejections only, keyed by id, and is `{}` for a clean file.
  A rejection carries the blob the finder actually read; `known` marks it `STALE` once
  the file has changed. `STALE` shows only that the file changed. If the upheld reason
  is still true for the current code, the finder does not report the finding.
- `contradicts` is present on a rejection that the session recorded with
  `resolve --contradicts`. It is the earlier fixed finding, copied from the history by
  the script. The owner sees both findings of a self-contradiction in the ledger diff.
  `known` does not print it, so a finder does not see the earlier finding.
- `proposals` holds each candidate for a new rule, for the owner to read in the
  ledger diff: each finding that cites no rule (`basis` is `none` or `uncited`) and
  that a session addressed, whatever the outcome, and each rule that a verifier
  suggested. `outcome` is the last outcome and `trail` is each outcome in order
  (`rejected`, `upheld`, `denied`, `fixed`). The entry stays until the owner removes it
  with `ledger.py proposals --close <id>`. `known` does not read `proposals`, so a
  finder does not see a fixed finding.
- `resolved` counts the findings on the file that a session addressed. Each finding
  counts one time. It is the denominator of the share of findings with no rule (§8).
  `ledger.py proposals --close-all` removes it.
- `deferred` holds each finding that a session deferred in the last round (§3), in
  full, keyed by id. `blob` is the content at which the session deferred it. A
  difference from the current content opens the finding again. `known` prints the
  entries, so a finder does not report them again. `drop-stale` and
  `proposals --close-all` do not touch them.
- Three subcommands write the file, under an exclusive `flock`, because verifiers run
  concurrently. `rule` sets `findings` and `proposals`, `resolve` sets `proposals`,
  `resolved`, and `deferred` only, and `record` sets `blob`. A session still cannot
  write an upheld rejection. `resolve --fixed` and an upheld rejection remove the
  `deferred` entry of the finding.

**Why a blob, not a commit.** An entry saying "reviewed at commit C" sits inside C's
tree, so writing C into it changes C; there is no fixed point. A blob is a fingerprint
of one file's bytes with no path or time in it, so the comparison the gate needs is the
comparison the entry makes directly. Two edges: a rename reads as a never-reviewed file
(correct — its context changed), and `git hash-object` must be given a path, not stdin,
so that `.gitattributes` filters produce the blob the index holds.

**Why committed, not local.** A consumed local "bill of health" leaves no record, so a
commit that skipped the hook is undetectable afterwards. A committed record survives a
clone and lets the gate ask its question repo-wide.

## 6. Configuration — `.quality/gate.json`

```json
{"mode": "enforce",
 "convergence": {"max_rounds": 3, "max_looks": 5, "no_rule_share": 0.10,
                 "no_rule_min_findings": 10},
 "scope": ["src/**/*.ts", "src/**/*.svelte", "src-tauri/src/**/*.rs",
           "**/*.test.ts", "src-tauri/**/tests/**/*.rs"],
 "finders": {
   "test":       {"match": ["**/*.test.ts", "src-tauri/**/tests/**/*.rs"],
                  "agents": ["code-smell-nitpicker", "doc-slop-reviewer",
                             "test-param-enforcer"]},
   "production": {"match": ["src/**", "src-tauri/src/**"],
                  "agents": ["code-smell-nitpicker", "doc-slop-reviewer"]}}}
```

The first matching finder class wins, so the test class is declared first. The finder
set lives here because `record` cannot know a review is complete without it: a review is
complete only when every configured finder has reported at the same blob.

`convergence` is optional; the values above are the defaults in the script.
`max_rounds` is the number of rounds that a file gets before it is recorded.
`max_looks` is the number of looks that a finder gets at a file in one round. Five is
the number of looks that the spot test measured (§8, *Looks*).
`no_rule_share` is the share of findings with no rule cited at which `status`
escalates to the owner. `no_rule_min_findings` is the smallest number of findings that
the share is calculated for: one finding of three is 33% and says nothing about the
rules.

## 7. Script surface — `scripts/swarm/ledger.py`

| subcommand | who runs it | what it does |
|---|---|---|
| `log <file> --agent --findings` | finder | mints ids, normalises, merges the look into the payload of the round or starts a round, drops repeats, consumes its input; refuses a round past `max_rounds`, a look that is not owed, and a `summary` that does not start with a citation (§4) |
| `known --file [--agent]` | finder | upheld rejections on the file, with `STALE` marking, and the deferred findings; with `--agent`, also the findings of the earlier looks of the round |
| `plan [--all]` | session | `<file>\t<finder set>` for every file owing a review; `--all` lists every in-scope file |
| `looks [--all] [--limit N]` | session | `<path>\t<finder>\tlook <n> of 5` for each look to start now, 30 lines at most; counts a try for each line that it prints |
| `status` | session | the verdict (`DONE`, `CONTINUE`, `ESCALATE`) and one action for each file in review; decides each stop rule (§8); lists the deferred findings; writes nothing |
| `history --file` | session | the fixed findings on the file, word for word; never given to a finder |
| `resolve <payload> --fixed --reject [--escalate] [--contradicts] [--defer]` | session | marks every finding; refuses a partial set and a payload that owes a look; keeps fixed findings in the history; counts the findings in `resolved`; writes each finding with no rule to `proposals`; `--defer` writes the finding to `deferred`, and is refused for a MAJOR finding and before the last round; a payload with deferred findings only becomes `.verified` |
| `escalate <file>` | session | last round only: the session agrees with a MAJOR finding, so the file goes to the owner |
| `batches` | session | `<tier>\t<payload paths>`, at most 10 source files each |
| `rule <payload> --verifier --uphold --deny [--rule]` | verifier, judge | the only writer of `findings`; adds the ruling to `proposals` for a finding with no rule or with a `--rule`; a payload with upheld rejections only becomes `.verified` |
| `show --id` | session | resolves an id against payloads, then the ledger |
| `record` | session | the only writer of `blob`; prints the rounds that each file needed and resets the count |
| `proposals` | session, owner | each finding with no rule that a session addressed, each rule that a verifier suggested, and each deferred finding |
| `proposals --close <id>`, `--close-all` | owner | removes what the owner decided on; `--close-all` also removes the `resolved` counts |
| `reset-rounds <file>…` | owner | lets an escalated file get more rounds |
| `gate` | CI, on each pull request | never run by hand |

`record` refuses a file on three grounds, each of which has been a real bug: a payload
still awaiting action (a finding nobody acted on is not a clean review); a configured
finder that did not report; payloads that disagree on the blob (a session fixed one
finder's finding and re-ran only that finder). A fourth ground is a `deferred` entry
from other content that no payload has: for example, its finder is not in the finder
set now. Tests: `python3 scripts/swarm/test_swarm.py`.

## 8. Flow

```
1. resolve scope        ledger.py plan
2. looks                ledger.py looks → one new graduate agent for each line (≤30);
                        repeat until it prints `no look is owed`; the whole batch
                        before anything else
                        → .unverified (merged findings) or .verified (clean)
   verdict              ledger.py status — after every wave and every step; the
                        session does the action that each line gives
3. session              ledger.py resolve — every finding fixed or rejected
   ├─ no rejections ──────────────────────────────────► step 6
   └─ rejections
        4. verify       ledger.py batches → middle (≤3) / senior (1) verifiers
                        upheld → ledger, removed from the payload
                        denied → back to unverified, returned by id
        5. denials      fix, or ONE judge appeal for the whole round
6. next round           step 2 again, for every file touched in 3 or 5
7. record               ledger.py record, then stage .quality/ledger.json
8. report               fixed / rejected / upheld / denied counts to the owner
```

A payload whose findings are all `fixed` is deleted. Step 6 is what produces the
`.verified` payloads step 7 needs: the session's edits keyed the old ones to content that
no longer exists, and mixing a re-run finder with a stale one is exactly what `record`
refuses.

### Convergence

A review must converge quickly. Two stop rules give the problem to the owner when it
does not. `ledger.py status` decides both, and it decides what each file needs next.
The session does not calculate a round, a limit, or a share: it runs `status` and does
what the output says. The first line is the verdict:

| verdict | meaning |
|---|---|
| `VERDICT: DONE` | no file is in review and no stop rule applies |
| `VERDICT: CONTINUE` | no stop rule applies; each line is one action |
| `VERDICT: ESCALATE` | a stop rule applies; each `ESCALATE` line goes to the owner word for word |

Each line after the verdict is one action, and the line gives the action in full:

| line | condition that the script found |
|---|---|
| `LOOK <file>` | the round started, and a finder owes a look; no fix yet |
| `FIX <file>` | no look is owed, findings wait for the session, and a round remains |
| `LAST ROUND <file>` | findings wait for the session in the last round: no edit; reject each false finding, defer (`resolve --defer`) each true finding that is not MAJOR, or run `escalate` for a true MAJOR finding |
| `VERIFY <file>` | each finding is marked, and rejections wait for a verifier |
| `RERUN <file>` | no payload at the current content, and a round remains: format, then `looks`. Also for a file that changed after a finding was deferred |
| `RECORD <file>` | each finder of the set has a clean payload at the current content |
| `ESCALATE FILE <file>` | last round, and one of: a verifier denied a rejection of a MAJOR finding; the session ran `escalate`; the file changed; no clean review at the current content. In any round: no agent logged a look after 3 tries |
| `ESCALATE RULES` | the share of findings with no rule is at the limit or above it |

1. **Three rounds per file.** A round is all the looks of the whole finder set on one
   content of a file: a maximum of five looks for each finder. Step 2 is round 1, and
   each pass through step 6 is one more. In the last round an
   edit has no round for its review, and `log` refuses a round 4. The session rejects
   what is false and sends it to a verifier. A payload in which each finding is an
   upheld rejection becomes a `.verified` payload, because the session changed nothing
   for it, so `record` accepts the file with no new finder run. The same applies to
   a true finding that is not MAJOR and that the session defers (§3): the next review
   of the file gets it. If a MAJOR finding that needs a code change remains, `status`
   gives the file to the owner. After the owner decides, `reset-rounds` gives the
   file new rounds.
2. **The share of findings with no rule.** A finding with `NO RULE`, or with no
   citation, is legitimate, but the goal is almost none: each one is a candidate for a
   new rule, and only the owner adds a rule. The share is calculated from the ledger:
   the `proposals` entries that cite no rule, divided by the sum of `resolved`. The
   findings that wait in open payloads count on both sides. The share therefore stays
   the same after the payloads are deleted, and it stays until the owner closes the
   entries. At 10% or more (of 10 findings or more), `status` prints `ESCALATE RULES`.
   The current batch continues, and no new batch starts before the owner answers.

### Looks

One agent does not find each finding in one pass. In a spot test (3 files, 2 finders),
new agents that got the earlier findings gave 30, 15, 12, 7, and 8 new findings in
looks 1 to 5. A senior judge found 8, 8, 3, 3, and 1 of them correct and not a
duplicate. One agent that was asked again in its own context gave almost nothing
after its first look. Thus each look is a new agent. The limit is five looks: each
look of the test gave a correct new finding, and the test has no data after look 5.

- **The script owns the loop.** `looks` prints each look that is owed, and the session
  starts one new agent for each line. A look of a finder on a file is in the output
  only after the look before it is logged, so the looks of one finder on one file run
  one after the other. Different files and different finders run together.
- **The script owns the merge.** `log` adds the new findings of a look to the payload
  of the finder and drops repeats (§4). No model merges, compares, or removes a
  finding.
- **A look that did not occur has no payload.** An agent can answer with no `log`
  call. The look then stays owed, and `looks` prints it again. Each printed line
  counts as one try in `history.json`. After 3 tries, `status` prints `ESCALATE FILE`.
- **The looks come before the fixer.** `status` prints `LOOK` and not `FIX` while a
  finder of the file owes a look, and `resolve` refuses a payload that owes a look.
- **A dispatcher is any caller of `looks`.** The session dispatches the agents
  directly. A depth-1 subagent can start agents in this harness, and a depth-2 agent
  cannot, so an orchestrator agent between the session and the finders is possible
  with no change to the script. It is not built (§11).

The whole file is reviewed again after each edit. An edit can legitimately cause a new
finding in code that nobody touched (for example, more duplication), so a review of the
diff only is deferred.

### Self-contradiction

A finder can report the text that an earlier finding asked for: one rule says "add the
contract to the doc comment", and the next round says "the comment repeats the code".
A fix for the second finding undoes the first, and the review does not converge. The
session rejects the second finding with `resolve --reject … --contradicts
"<id>=<earlier id>"`. The script copies the earlier finding from the history into the
rejection and starts the reason with `reviewer agent is contradicting itself`. The
verifier sees both findings. When it upholds, both go to the ledger, where the owner
reads them in the PR and changes the rule that caused the conflict.

Batching is per tier, not per language, which is why the verifiers are language-agnostic
agents. All of a file's payloads go to the same batch (two agents must never write the
same payload), and a file with any `--escalate` rejection goes whole to the senior batch.
Escalation is the session's own call, for arguments it expects to lose.

## 9. Rule proposals

A finding with no rule is a candidate for a new rule. Each one that a session
addresses gets a durable record in `proposals`, whatever its outcome, and the owner
reads the records in the ledger diff of the PR:

| what occurred | the record in `proposals[id]` |
|---|---|
| the session fixed it | `trail: [fixed]`, written by `resolve` |
| the session rejected it, no ruling yet | `trail: [rejected]`, written by `resolve` |
| a verifier upheld the rejection | `trail: [rejected, upheld]`, written by `rule`; the rejection is also in `findings` |
| a verifier denied the rejection | `trail: [rejected, denied]`, written by `rule` |
| the session then fixed it | `trail: [rejected, denied, fixed]` |
| a verifier wrote a rule on a finding that cites a rule | an entry with `rule`, for an uphold and for a denial |

A rule on an upheld rejection is also in `findings[id].rule`, where every future finder
on that file reads it.

A verifier rules on the source as it finds it, then says what the owner should codify.
When the finding is accurate but rests on an unsettled rule it **denies**; when the
finder is the one out of line it **upholds**. It attaches the rule with
`rule --rule "<id>=<rule>"` in both cases. `ledger.py proposals` lists everything on
record. A rule that the owner keeps is written into `CLAUDE.md` or the agent's own
instructions, so the next sweep verifies it instead of re-proposing it, and the owner
closes the proposal with `ledger.py proposals --close <id>`. After a change of the
rules, `ledger.py proposals --close-all` removes each entry and starts the count again.

## 10. Pull request gate — `ledger.py gate`

Run from the `Frontend` job in `.github/workflows/ci.yml`. It checks the head of the
pull request, so a single commit in the branch can be unreviewed. Three questions, any of which blocks at
`mode: enforce` and only prints otherwise:

1. **Every in-scope tracked file is reviewed at the content being committed.** The
   ledger is read out of the index (`git show :.quality/ledger.json`), never off disk,
   and the sweep is repo-wide: a file that changed and then stopped being touched is
   exactly the one a staged-only check never asks about again.
2. **No `.unverified` payload anywhere in `.swarm/`.** An outstanding payload is a round
   somebody started and abandoned.
3. **If `.quality/ledger.json` changed, it is staged.** Check 1 reads the index, so this
   names the actual cause when a recorded review still reports as unreviewed.

The gate never invokes models and reads no file content; the whole scope costs two
`git ls-files` calls and a dictionary lookup per file.

## 11. Decisions

| decision | choice | rejected |
|---|---|---|
| verdict store | hash-keyed sidecar ledger, tracked | in-file annotations (source churn); git notes (fragile tooling); a local consumed bill (no record after the fact) |
| freshness | binary blob match | a drift band by diff size (buys the right to accumulate unreviewed lines and needs a threshold to defend); commit hashes (no fixed point); timestamps |
| gate coverage | every in-scope file, once per pull request | staged files only (a file changed once and then left alone is never asked again) |
| open findings | none survive: fixed, or rejected and upheld; the one exception is a deferred finding (row below) | scores and ratchets ("no worse" is satisfied by standing still); "confirmed but left" and "downgraded" verdicts (debt with no owner) |
| rejections at commit | ruled on before the commit lands | parked and adjudicated on the owner's schedule (nothing read them until the pile was large) |
| fixes | never verified by an agent | verifying every finding (pays a mid-tier agent to agree about findings nobody contested) |
| anchor | symbol, or `<file>`, plus line ranges that are true for the blob of the payload | line numbers as the only anchor (drift with the first edit) |
| looks in a round | a maximum of five, each by a new agent that gets the earlier findings | one agent that looks again in its own context (almost nothing after look 1); a limit of three looks (looks 4 and 5 gave correct new findings); more than five looks (no data) |
| who merges the looks | `ledger.py log`: the same rule on overlapping lines is a repeat | a model that merges (not repeatable, and it rewrites findings) |
| who dispatches the looks | the session, from the lines of `ledger.py looks` | an orchestrator agent (possible, not built: its only job is the dispatch loop, it hides the agents in flight from the session that must keep the cap, and a wrong report from it costs a wave) |
| finding transport | `.swarm/` payloads written by the agents' own script calls | chat envelopes parsed by the session (most of a run's cost was the session re-reading findings) |
| suppressions | none; an upheld rejection is the permanent silence | owner-written substring matches the finders never see |
| script surface | one script, one subcommand per job; `resolve` and `rule` split | a script per stage sharing a library |
| stop rule | three finder rounds per file, counted by the script, then the owner | more rounds until clean (eleven rounds did not converge); a count kept by the session (lost when the context is compacted) |
| a true finding with no round left | MAJOR: the file goes to the owner. Not MAJOR: deferred in the ledger, and open again in the next review that the file owes | each such file to the owner (a minor finding stopped the commit); closed by the owner in batches (nothing makes the owner read them); dropped when the file changes (the finding is lost) |
| finder memory | upheld rejections, deferred findings, and the findings of the earlier looks of the same round; nothing else of an earlier round | a list of fixed findings given to the finder (it stops being a fresh look) |
| review after an edit | the whole file | the diff only (deferred: an edit can cause a finding in untouched code) |
| suggested rules | in the ledger, for every outcome of a `NO RULE` finding | the verifier's result line (lost when the payload and the context go) |
| a finder against its earlier fix | rejected as a self-contradiction, both findings in the ledger | fix it again (the two rules alternate and the review never ends) |

## 12. Non-goals

- No adversarial hardening (§1).
- No dependency blobs: an entry covers one file and says nothing about its imports
  changing. The finder contract bounds reads to the target plus a direct import.
- No commit hashes anywhere, and no timestamp beside a fingerprint.
- No scores, weights or aggregate metrics; the report is the counts in step 8. The one
  exception is the share of findings with no rule, which is a stop rule and not a score.
- No memory of fixed findings for finders, and no review of the diff only (§8).
- The ledger is written `sort_keys=True`, in path order, so an entry stays at a stable
  place in the diff instead of moving with its finding count.
