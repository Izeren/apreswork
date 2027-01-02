#!/usr/bin/env python3
# Copyright 2026 Aleksandr Iushmanov (@izeren)
# SPDX-License-Identifier: Apache-2.0
"""The swarm ledger: query it, write to it, and gate pull requests on it.

`.quality/ledger.json` is `{path: {"blob": str, "findings": {id: finding},
"proposals": {id: proposal}, "resolved": int}}`. `blob` is the content every finder
agreed it reviewed; freshness is that blob compared with the one being committed.
`findings` holds upheld rejections only, keyed by id, and is empty for a file that came
back clean. `proposals` holds the candidates for a new rule, for the owner: each
finding that cites no rule and that a session addressed (fixed, rejected, upheld,
denied), and each rule that a verifier suggested. `resolved` counts the findings that
a session addressed; `status` calculates the share of findings with no rule from these
two. A finder reads `findings` only. In-flight rounds live in gitignored `.swarm/`
payloads, so the committed ledger is the whole durable record.

`.swarm/history.json` is local state for one working copy. It counts the finder rounds
per file, it keeps the text of each fixed finding after its payload is deleted, it
marks a file that the session gave to the owner, and it counts how often `looks` asked
for a look that no agent logged. The session reads the fixed text to show that a
finder contradicts an earlier finder. A finder never reads it.

A round gives each finder a maximum of `max_looks` looks at a file, each look by a new
agent. `log` merges the looks into the one payload of the finder, `known` gives a look
the findings of the earlier looks, and `looks` lists the looks that are owed.
"""
from __future__ import annotations

import argparse
import contextlib
import fcntl
import json
import re
import subprocess
import sys
import uuid
from datetime import datetime, timezone
from pathlib import Path, PurePosixPath

QUALITY_DIR, SWARM_DIR = ".quality", ".swarm"
LEDGER_FILE, CONFIG_FILE = "ledger.json", "gate.json"
SEVERITIES = ("MAJOR", "MINOR")
FILE_SCOPE = "<file>"
GROUP_RULE_AGENT = "test-param-enforcer"
GROUP_TESTS_RE = re.compile(r"tests \[([^\]]+)\]")
PAIR_RE = re.compile(r"^([0-9a-fA-F-]+)\s*=\s*(.+)$", re.DOTALL)
BATCH_FILES = 10
HISTORY_FILE = "history.json"
RULE_CITATION_RE = re.compile(r"\bRULE\([^)]*\):")
NO_RULE_PREFIX = "NO RULE"
CONTRADICTION = "reviewer agent is contradicting itself"
RULE_QUOTE_RE = re.compile(r"\bRULE\([^)]*\):\s*\"([^\"]*)\"")
# What `log` tells a finder whose `summary` does not start with a citation.
CITATION_FIRST = (
    "'summary' must start with the rule citation. Write"
    " `RULE(agent): \"<the rule, word for word>\"` or"
    " `RULE(<file> §<section>): \"<the rule>\"` first. If no rule applies, write"
    " `NO RULE: <what is wrong>` first. Put all other text (ORIGINAL, GROUP, ROWS)"
    " after it")
MAX_LOOKS = 5
# `looks` asks for the same look this many times. Then the file goes to the owner.
LOOK_ATTEMPTS = 3
# The most lines that `looks` prints: the cap on graduate agents in flight.
WAVE = 30
# Overridden by the `convergence` object in gate.json. A share below `no_rule_min`
# findings is noise: one finding of three is 33%.
CONVERGENCE = {"max_rounds": 3, "max_looks": MAX_LOOKS, "no_rule_share": 0.10,
               "no_rule_min_findings": 10}


# ------------------------------------------------------------------ plumbing

def git(root: Path, *args: str) -> str:
    return subprocess.run(["git", *args], cwd=root, capture_output=True,
                          text=True, check=True).stdout

def repo_root(anchor: str | None = None) -> Path:
    """The repo holding `anchor`, or the one the caller is standing in.

    Dispatched finders inherit the parent session's cwd, which is not necessarily the
    repo under review, so any subcommand handed a path resolves the root from that path
    instead. Deriving it from cwd alone once wrote a payload into a neighbouring repo.
    """
    here = Path.cwd() if anchor is None else Path(anchor).resolve().parent
    return Path(git(here, "rev-parse", "--show-toplevel").strip()).resolve()

def relative(root: Path, value: str) -> str:
    """Repo-relative POSIX path, or a loud failure.

    Never fall back to the value verbatim: an absolute path that survives into
    `payload_path` names a file the repo does not have, and the finder-set check then
    reads that as one more finder that never reported.
    """
    try:
        return Path(value).resolve().relative_to(root).as_posix()
    except ValueError:
        raise ValueError(f"{value} is not inside {root}") from None

def payload_path(root: Path, agent: str, rel: str, state: str) -> Path:
    return root / SWARM_DIR / f"{agent}.{rel.replace('/', '__')}.{state}"

def load_config(root: Path) -> dict:
    return json.loads((root / QUALITY_DIR / CONFIG_FILE).read_text(encoding="utf-8"))

def load_ledger(root: Path) -> dict:
    path = root / QUALITY_DIR / LEDGER_FILE
    return json.loads(path.read_text(encoding="utf-8")) if path.is_file() else {}

def update_json(path: Path, mutate) -> dict:
    """Read -> mutate -> write under an exclusive lock.

    Three verifiers run at once and every uphold rewrites the whole file, so the read
    is locked too: two that both read before either writes would each save a ledger
    missing the other's ruling. If `mutate` raises, the file keeps its old content.
    """
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "a+", encoding="utf-8") as handle:
        fcntl.flock(handle, fcntl.LOCK_EX)
        handle.seek(0)
        text = handle.read()
        data = json.loads(text) if text.strip() else {}
        mutate(data)
        handle.seek(0)
        handle.truncate()
        handle.write(json.dumps(data, indent=2, sort_keys=True) + "\n")
        return data

def update_ledger(root: Path, mutate) -> dict:
    return update_json(root / QUALITY_DIR / LEDGER_FILE, mutate)

@contextlib.contextmanager
def locked(root: Path):
    """One `log` at a time. A look reads the payload of the earlier looks and writes
    the merged one, so two that run together would each lose the other's findings."""
    path = root / SWARM_DIR / ".lock"
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "a", encoding="utf-8") as handle:
        fcntl.flock(handle, fcntl.LOCK_EX)
        yield

def history_path(root: Path) -> Path:
    return root / SWARM_DIR / HISTORY_FILE

def load_history(root: Path) -> dict:
    """`{"rounds": {file: {agent: n}}, "fixed": {file: {id: finding}}}`."""
    path = history_path(root)
    return json.loads(path.read_text(encoding="utf-8")) if path.is_file() else {}

def convergence(config: dict) -> dict:
    return {**CONVERGENCE, **config.get("convergence", {})}

def file_round(history: dict, rel: str) -> int:
    """The finders of one file run together, so the highest count is the round."""
    return max(history.get("rounds", {}).get(rel, {}).values(), default=0)

def basis_of(summary: str) -> str:
    """`rule`: the finding cites one. `none`: the finder said `NO RULE`, which is a
    suggestion for a new rule. `uncited`: neither form, which is a format fault and
    counts as no rule cited."""
    if summary.startswith(NO_RULE_PREFIX):
        return "none"
    return "rule" if RULE_CITATION_RE.search(summary) else "uncited"

def citation_first(summary: str) -> bool:
    """The summary starts with `RULE(...):` or with `NO RULE`. `log` refuses all other
    summaries, so `basis` is `uncited` only for a finding of an older payload."""
    return (summary.startswith(NO_RULE_PREFIX)
            or RULE_CITATION_RE.match(summary) is not None)

def rejections_for(ledger: dict, rel: str) -> list[dict]:
    """Upheld rejections on one file, each carrying its id folded back in."""
    found = ledger.get(rel, {}).get("findings", {})
    return [{"id": fid, **f} for fid, f in sorted(found.items())]

def _glob_to_re(pattern: str) -> re.Pattern[str]:
    parts: list[str] = []
    i = 0
    while i < len(pattern):
        if pattern[i : i + 3] == "**/":
            parts.append("(?:.+/)?")
            i += 3
        elif pattern[i : i + 2] == "**":
            parts.append(".*")
            i += 2
        elif pattern[i] == "*":
            parts.append("[^/]*")
            i += 1
        elif pattern[i] == "?":
            parts.append("[^/]")
            i += 1
        else:
            parts.append(re.escape(pattern[i]))
            i += 1
    return re.compile("".join(parts))

def in_scope(rel: str, scope: list[str]) -> bool:
    return any(_glob_to_re(p).fullmatch(rel) for p in scope)

def finders_for(rel: str, config: dict) -> list[str]:
    """The finder set this file owes. First match wins, so declaration order matters:
    a test file matches the production globs too."""
    for spec in config.get("finders", {}).values():
        if in_scope(rel, spec.get("match", [])):
            return list(spec.get("agents", []))
    return []

def tracked_in_scope(root: Path, scope: list[str]) -> list[str]:
    return [f for f in git(root, "ls-files").splitlines() if in_scope(f, scope)]

def write_blob(root: Path, rel: str) -> str:
    return git(root, "hash-object", "-w", "--", rel).strip()

def indexed_blobs(root: Path) -> dict[str, str]:
    """Tracked path -> index blob, in one call. NUL-separated so paths needing quotes
    survive; a C-quoted key matches no ledger entry and would read as never reviewed."""
    blobs = {}
    for record in git(root, "ls-files", "-s", "-z").split("\0"):
        meta, _, path = record.partition("\t")
        fields = meta.split()
        if path and len(fields) > 1:
            blobs[path] = fields[1]
    return blobs

def worktree_blobs(root: Path, paths: list[str]) -> dict[str, str]:
    """Path -> hash of the content on disk: what a finder would read, as opposed to
    what a commit would contain."""
    present = [p for p in paths if (root / p).is_file()]
    if not present:
        return {}
    return dict(zip(present, git(root, "hash-object", "--", *present).split()))

def owes_review(entry: dict | None, blob: str | None) -> bool:
    """Any difference counts — there is no tolerance band. `blob is None` means no
    content to compare, which is not the same as unreviewed."""
    if entry is None or "blob" not in entry:
        return True
    return blob is not None and blob != entry["blob"]

def read_payloads(root: Path, suffixes=(".verified", ".unverified")) -> list[tuple]:
    swarm = root / SWARM_DIR
    out = []
    for path in sorted(swarm.iterdir()) if swarm.is_dir() else []:
        if path.suffix in suffixes:
            try:
                out.append((path, json.loads(path.read_text(encoding="utf-8"))))
            except json.JSONDecodeError:
                continue
    return out

def open_payload(value: str) -> tuple[Path, dict]:
    path = Path(value)
    if path.suffix != ".unverified" or not path.is_file():
        raise ValueError(f"not an existing .unverified payload: {value}")
    return path, json.loads(path.read_text(encoding="utf-8"))

def parse_pairs(specs: list[str], flag: str) -> dict[str, str]:
    """`--<flag> "<id>=<reason>"`, repeatable. The reason is required: upheld
    rejections are the dataset the finders are tuned from, so "not real" is a
    wasted sample."""
    pairs: dict[str, str] = {}
    for spec in specs:
        match = PAIR_RE.match(spec.strip())
        if not match or not match.group(2).strip():
            raise ValueError(f"bad --{flag} '{spec}': expected '<finding id>=<reason>'")
        if match.group(1) in pairs:
            raise ValueError(f"duplicate --{flag} for {match.group(1)}")
        pairs[match.group(1)] = match.group(2).strip()
    return pairs

def save(path: Path, payload: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")


# ------------------------------------------------------------------- writers

def parse_lines(value) -> list[list[int]]:
    """`[[12, 18], [40, 40]]`: one range for each site, 1-based and inclusive.

    A site can also be a number or a `"12-18"` string: a finder that writes the range
    another way still gives the range.
    """
    def is_int(n) -> bool:
        return isinstance(n, int) and not isinstance(n, bool)

    def one(site) -> list[int]:
        if is_int(site):
            nums = [site]
        elif isinstance(site, str):
            nums = [int(n) for n in re.findall(r"\d+", site)]
        elif isinstance(site, list) and all(is_int(n) for n in site):
            nums = site
        else:
            raise ValueError
        if len(nums) not in (1, 2) or nums[0] < 1 or nums[-1] < nums[0]:
            raise ValueError
        return [nums[0], nums[-1]]

    if value is None or value == []:
        raise ValueError("missing 'lines': give [[first, last]] for each site")
    pair = isinstance(value, list) and len(value) == 2 and all(is_int(n) for n in value)
    try:
        return sorted(one(site) for site in
                      ([value] if pair or not isinstance(value, list) else value))
    except ValueError:
        raise ValueError(f"bad 'lines' {json.dumps(value)}: expected"
                         " [[first, last], ...] with 1 <= first <= last") from None

def rule_key(item: dict) -> str | None:
    """The quoted rule of a finding, without case and punctuation. `None` for a
    finding with no rule: nothing shows that two of those are the same finding."""
    if item.get("basis") != "rule":
        return None
    quote = RULE_QUOTE_RE.search(item["summary"])
    return re.sub(r"[^a-z0-9]+", "", quote.group(1).lower()) or None if quote else None

def repeat_of(item: dict, earlier: list[dict]) -> str | None:
    """The id of the earlier finding that `item` repeats: the same rule, and each
    site of `item` overlaps a site of the earlier finding. A finding with one site
    that the earlier finding does not have is new."""
    key = rule_key(item)
    if key is None:
        return None
    for old in earlier:
        if rule_key(old) == key and all(
                any(a <= d and c <= b for c, d in old.get("lines", []))
                for a, b in item["lines"]):
            return str(old["id"])
    return None

def untouched(payload: dict) -> bool:
    """The session did not mark a finding of this payload yet."""
    return all(f.get("status") == "unverified" and "prior" not in f
               for f in payload["findings"])

def normalize(raw: dict, agent: str) -> dict:
    summary = str(raw.get("summary", "")).strip()
    if not summary:
        raise ValueError("missing 'summary'")
    lines = parse_lines(raw.get("lines"))
    severity = str(raw.get("severity", "")).strip().upper()
    if severity not in SEVERITIES:
        severity = "MINOR"
    if agent == GROUP_RULE_AGENT and (group := GROUP_TESTS_RE.search(summary)):
        names = [n for n in group.group(1).split(",") if n.strip()]
        severity = "MAJOR" if len(names) >= 3 else "MINOR"
    count = re.search(r"\d+", str(raw.get("count", "1")))
    # `<file>` is a first-class anchor, not a degraded one: a finder that cannot name
    # the enclosing item should say so rather than invent one. `lines` is true for the
    # blob of the payload only: it drifts with the first edit, and `symbol` does not.
    return {"id": str(uuid.uuid4()),
            "symbol": str(raw.get("symbol", "")).strip() or FILE_SCOPE,
            "lines": lines,
            "severity": severity,
            "count": max(1, int(count.group())) if count else 1,
            "summary": summary,
            "fix": str(raw.get("fix", "")).strip(),
            "basis": basis_of(summary),
            "status": "unverified"}

def start_round(root: Path, rel: str, agent: str, limit: int) -> int:
    """Count one more finder run on this file, or refuse it.

    The count is in a file and not in the session, because a compacted session does
    not remember how many rounds it ran. A review that is not clean after `limit`
    rounds does not converge, and one more round only hides that from the owner.
    """
    started = []

    def bump(history: dict) -> None:
        rounds = history.setdefault("rounds", {}).setdefault(rel, {})
        if rounds.get(agent, 0) >= limit:
            raise ValueError(
                f"round limit {limit} reached for {rel}: the review did not converge."
                " Do not run this finder again. The session escalates the file to the"
                " owner (`ledger.py status`)")
        rounds[agent] = rounds.get(agent, 0) + 1
        started.append(rounds[agent])

    update_json(history_path(root), bump)
    return started[0]

def log(root: Path, rel: str, agent: str, payload: dict, now: str) -> str:
    raw = payload.get("findings")
    if not isinstance(raw, list):
        raise ValueError("payload must contain a 'findings' list")
    findings = []
    for i, item in enumerate(raw):
        if not isinstance(item, dict):
            raise ValueError(f"finding {i}: not an object")
        try:
            findings.append(normalize(item, agent))
            if not citation_first(findings[-1]["summary"]):
                raise ValueError(CITATION_FIRST)
        except ValueError as exc:
            raise ValueError(f"finding {i}: {exc}") from exc
    total = len((root / rel).read_text(encoding="utf-8", errors="replace").splitlines())
    for i, item in enumerate(findings):
        if (last := max(end for _, end in item["lines"])) > total:
            raise ValueError(f"finding {i}: 'lines' ends at {last}, and the file has"
                             f" {total} line(s)")
    limits = convergence(load_config(root))
    with locked(root):
        blob = write_blob(root, rel)
        open_path = payload_path(root, agent, rel, "unverified")
        try:
            prior = json.loads(open_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            prior = None
        same_content = prior is not None and prior.get("blob") == blob
        if same_content and not (prior.get("open") and untouched(prior)):
            # One more run replaces the merged list, and the session loses findings
            # that it did not address.
            raise ValueError(
                f"no look is owed for {agent} on {rel}: its findings at this content"
                " wait for the session or a verifier. Do not run this finder again")
        if same_content:
            look, number = prior["looks"] + 1, prior["round"]
            kept, repeats = prior["findings"], prior.get("repeats", [])
        else:
            look, repeats = 1, []
            number = start_round(root, rel, agent, limits["max_rounds"])
            kept = reopened(load_ledger(root), rel, agent, blob)
        fresh = []
        for item in findings:
            if (old := repeat_of(item, kept)) is not None:
                repeats.append({"look": look, "of": old, "symbol": item["symbol"],
                                "lines": item["lines"], "summary": item["summary"]})
            else:
                fresh.append({**item, "look": look})
        merged = kept + fresh
        # Any finding at all routes to verification, whatever its severity: an
        # unjudged MINOR is indistinguishable from a false positive.
        state = "unverified" if merged else "verified"
        path = payload_path(root, agent, rel, state)
        # `open`: this look found a new finding and a look remains, so one more agent
        # looks. A look that finds nothing new closes the looks of the round.
        save(path, {"file": rel, "agent": agent, "blob": blob, "reviewed_at": now,
                    "round": number, "looks": look,
                    "open": bool(fresh) and look < limits["max_looks"],
                    "findings": merged, **({"repeats": repeats} if repeats else {})})
        payload_path(root, agent, rel,
                     "verified" if merged else "unverified").unlink(missing_ok=True)
    update_json(history_path(root),
                lambda history: history.get("asked", {}).get(rel, {}).pop(agent, None))
    majors = sum(1 for f in fresh if f["severity"] == "MAJOR")
    dropped = len(findings) - len(fresh)
    return (f"logged: {agent} on {rel} — look {look} of {limits['max_looks']},"
            f" {len(fresh)} new finding(s), {majors} MAJOR"
            + (f", {dropped} repeat(s) of an earlier look dropped" if dropped else "")
            + (f", {again} deferred finding(s) open again"
               if (again := sum(1 for f in merged if f.get("carried"))) else "")
            + f" -> {SWARM_DIR}/{path.name}")

def cites_no_rule(item: dict) -> bool:
    return item.get("basis", basis_of(str(item.get("summary", "")))) != "rule"

def keep_proposal(led: dict, payload: dict, item: dict, outcome: str, now: str,
                  **extra: str) -> None:
    """Write one candidate for a new rule into the ledger, or add an outcome to it.

    The entry has the finding in full, because its payload is deleted and the owner
    reads the ledger diff cold. `trail` keeps each outcome in order (`rejected`,
    `denied`, `fixed`), so the owner sees how the finding was addressed.
    """
    kept = led.setdefault(payload["file"], {}).setdefault("proposals", {})
    prior = kept.get(str(item["id"]), {})
    kept[str(item["id"])] = {
        **prior, "agent": payload["agent"], "symbol": item["symbol"],
        "severity": item["severity"], "summary": item["summary"],
        "fix": item.get("fix", ""), "basis": item.get("basis",
                                                      basis_of(item["summary"])),
        "outcome": outcome, "trail": [*prior.get("trail", []), outcome],
        "at": now, **extra}

def resolve(root: Path, path: Path, payload: dict, fixed: set[str],
            rejected: dict[str, str], escalated: set[str],
            contradicts: dict[str, str], now: str,
            deferred: frozenset[str] | set[str] = frozenset()) -> str:
    """`deferred`: the session agrees with the finding, the file has no round left
    for the review of a fix, and the finding is not MAJOR. The finding goes into the
    ledger, and `log` opens it again in the next review of the file. No verifier rules
    on it: it is not a claim that the finding is false."""
    rel = payload["file"]
    # Each look comes before the fixer: a fix changes the content, and the look that
    # is owed then reads code that the earlier looks did not.
    if payload.get("open") and (root / rel).is_file() and payload["blob"] == git(
            root, "hash-object", "--", rel).strip():
        raise ValueError(f"a look is owed for {payload['agent']} on {rel}: run"
                         " `ledger.py looks` before you address a finding")
    payload["open"] = False
    ids = {str(f["id"]) for f in payload["findings"]}
    deferred = set(deferred)
    if unknown := sorted((fixed | set(rejected) | escalated | set(contradicts)
                          | deferred) - ids):
        raise ValueError(f"no such finding in this payload: {', '.join(unknown)}")
    if both := sorted(fixed & set(rejected)):
        raise ValueError(f"marked both fixed and rejected: {', '.join(both)}")
    if both := sorted(deferred & (fixed | set(rejected))):
        raise ValueError(f"marked deferred and also fixed or rejected: {', '.join(both)}")
    if deferred and file_round(load_history(root), rel) < convergence(
            load_config(root))["max_rounds"]:
        raise ValueError(f"--defer applies only in the last round, and {rel} has a"
                         " round left: fix the finding")
    if major := sorted(str(f["id"]) for f in payload["findings"]
                       if str(f["id"]) in deferred and f["severity"] == "MAJOR"):
        raise ValueError(f"a MAJOR finding cannot be deferred: {', '.join(major)} —"
                         f" reject it, or run `ledger.py escalate {rel}`")
    if stray := sorted(escalated - set(rejected)):
        raise ValueError(f"--escalate only applies to a rejection: {', '.join(stray)}")
    if stray := sorted(set(contradicts) - set(rejected)):
        raise ValueError("--contradicts only applies to a rejection: "
                         + ", ".join(stray))
    if missing := sorted(ids - fixed - set(rejected) - deferred):
        raise ValueError("every finding needs a mark, whatever its severity; missing "
                         + ", ".join(missing))
    # The earlier finding comes from the history, word for word. A session that
    # retypes it from a compacted context gives the owner a paraphrase to review.
    earlier = load_history(root).get("fixed", {}).get(rel, {})
    if absent := sorted(e for e in contradicts.values() if e not in earlier):
        raise ValueError(f"not a fixed finding in the history of {rel}:"
                         f" {', '.join(absent)} — see `ledger.py history --file`")
    before = {str(f["id"]): f.get("status") for f in payload["findings"]}
    for item in payload["findings"]:
        fid = str(item["id"])
        for key in ("reason", "escalate", "contradicts"):
            item.pop(key, None)
        item["status"] = ("fixed" if fid in fixed else
                          "deferred" if fid in deferred else "rejected")
        if fid in rejected:
            item["reason"] = rejected[fid]
            if fid in escalated:
                item["escalate"] = True
        if fid in contradicts:
            item["contradicts"] = {"id": contradicts[fid], **earlier[contradicts[fid]]}
            if not item["reason"].startswith(CONTRADICTION):
                item["reason"] = f"{CONTRADICTION}: {item['reason']}"
    done = {str(f["id"]): f for f in payload["findings"] if str(f["id"]) in fixed}
    if done:
        update_json(history_path(root), lambda history: history.setdefault(
            "fixed", {}).setdefault(rel, {}).update(
                {fid: {"agent": payload["agent"], "round": payload.get("round"),
                       "symbol": f["symbol"], "summary": f["summary"],
                       "fix": f.get("fix", ""), "at": now}
                 for fid, f in done.items()}))
    # Writes `resolved`, `proposals`, and `deferred` only. A session still has no path
    # to `findings`: it cannot turn its own rejection into a permanent record.
    # `resolved` is the denominator of the no-rule share, so each finding counts one
    # time: a finding that a verifier denied comes back with `prior`, and a second
    # `resolve` on the same payload finds the mark of the first.
    # A finding that was deferred and is open again was counted when it was deferred.
    first_time = sum(1 for f in payload["findings"]
                     if before[str(f["id"])] == "unverified" and "prior" not in f
                     and not f.get("carried"))
    changed = [f for f in payload["findings"]
               if before[str(f["id"])] != f["status"] and cites_no_rule(f)]

    def keep(led: dict) -> None:
        entry = led.setdefault(rel, {})
        entry["resolved"] = entry.get("resolved", 0) + first_time
        for item in changed:
            keep_proposal(led, payload, item, item["status"], now)
        # The finding in full: its payload goes, and the next review reads the ledger.
        # `blob` is the content at which it is deferred. Other content opens it again.
        for item in payload["findings"]:
            if str(item["id"]) in deferred:
                entry.setdefault("deferred", {})[str(item["id"])] = {
                    "agent": payload["agent"], "symbol": item["symbol"],
                    "severity": item["severity"], "summary": item["summary"],
                    "fix": item.get("fix", ""), "at": now, "blob": payload["blob"]}
        settle_deferred(entry, fixed)

    update_ledger(root, keep)
    head = f"resolved: {payload['agent']} on {payload['file']}"
    also = (f", {len(deferred)} deferred to the next review of the file"
            if deferred else "")
    if not rejected:
        path.unlink()
        if deferred and not fixed:
            # The session changed nothing for this payload and no finding waits: a
            # clean review of this content, as after upheld rejections only.
            save(payload_path(root, payload["agent"], rel, "verified"),
                 {**payload, "findings": []})
            return f"{head} — {also[2:]}: the payload is clean"
        return f"{head} — {len(fixed)} all fixed{also}, payload removed"
    save(path, payload)
    return (f"{head} — {len(fixed)} fixed, {len(rejected)} rejected{also},"
            " awaiting a verifier")

def rule(root: Path, path: Path, payload: dict, upheld: dict[str, str],
         denied: dict[str, str], rules: dict[str, str], verifier: str,
         now: str) -> str:
    by_id = {str(f["id"]): f for f in payload["findings"]}
    ruled = set(upheld) | set(denied)
    if orphan := sorted(set(rules) - ruled):
        raise ValueError("a rule proposal rides on a ruling in the same call:"
                         f" {', '.join(orphan)}")
    if unknown := sorted(ruled - set(by_id)):
        raise ValueError(f"no such finding in this payload: {', '.join(unknown)}")
    if both := sorted(set(upheld) & set(denied)):
        raise ValueError(f"both upheld and denied: {', '.join(both)}")
    if stray := sorted(f for f in ruled if by_id[f].get("status") != "rejected"):
        raise ValueError(f"not marked rejected, not yours to rule on: {', '.join(stray)}")
    open_ones = {f for f, v in by_id.items() if v.get("status") == "rejected"}
    if missing := sorted(open_ones - ruled):
        raise ValueError(f"every rejection needs a ruling; missing {', '.join(missing)}")
    # Keyed by id and the value does not repeat it — the ledger stores it once, as the
    # key, and `rejections_for` folds it back in on read. `rule` is optional and rides
    # here rather than in a spool of its own: the proposal is only ever read alongside
    # the rejection that prompted it. `contradicts` is the earlier finding in full, so
    # the owner sees both sides of a self-contradiction in the ledger diff.
    records = {fid: {"agent": payload["agent"], "symbol": by_id[fid]["symbol"],
                     "severity": by_id[fid]["severity"],
                     "summary": by_id[fid]["summary"],
                     "session_reason": by_id[fid].get("reason", ""),
                     "verifier_reason": reason, "verifier": verifier,
                     "at": now, "blob": payload["blob"],
                     **({"contradicts": by_id[fid]["contradicts"]}
                        if "contradicts" in by_id[fid] else {}),
                     **({"rule": rules[fid]} if fid in rules else {})}
               for fid, reason in upheld.items()}
    # `proposals` gets each ruling on a finding that cites no rule, and each rule that
    # the verifier suggested. A denial leaves no record in `findings`, and a verifier's
    # result line does not survive a compacted session.
    proposed = [(dict(by_id[fid]), outcome,
                 {"verifier": verifier, "verifier_reason": reason,
                  **({"rule": rules[fid]} if fid in rules else {})})
                for outcome, rulings in (("upheld", upheld), ("denied", denied))
                for fid, reason in rulings.items()
                if fid in rules or cites_no_rule(by_id[fid])]
    for fid, reason in denied.items():
        item = by_id[fid]
        # Both sides survive: a disagreement with one side overwritten is not one.
        item.setdefault("prior", []).append(
            {"status": "rejected", "reason": item.get("reason", "")})
        item["prior"].append({"status": "denied", "reason": reason, "by": verifier})
        item["status"] = "unverified"
        for key in ("reason", "escalate", "contradicts"):
            item.pop(key, None)
    payload["findings"] = [f for f in payload["findings"] if str(f["id"]) not in upheld]
    if records or proposed:
        # Never sets `blob`: the review is not complete until the whole finder set
        # comes back clean, which is `record`'s question.
        def keep(led: dict) -> None:
            entry = led.setdefault(payload["file"], {})
            if records:
                entry.setdefault("findings", {}).update(records)
                settle_deferred(entry, records)
            for item, outcome, extra in proposed:
                keep_proposal(led, payload, item, outcome, now, **extra)
        update_ledger(root, keep)
    head = (f"ruled: {payload['agent']} on {payload['file']} — {len(upheld)} upheld,"
            f" {len(denied)} denied")
    if rules:
        head += f", {len(rules)} rule(s) proposed"
    if all(f.get("status") == "deferred" for f in payload["findings"]):
        # Each finding was a rejection that is upheld, or is deferred in the ledger to
        # the next review, so the session changed nothing for this payload. The finder read
        # this content and no finding waits: that is a clean review, and it needs no
        # new finder round.
        path.unlink()
        save(payload_path(root, payload["agent"], payload["file"], "verified"),
             {**payload, "findings": []})
        return head + ", no finding remains: the payload is clean"
    if all(f.get("status") in ("fixed", "deferred") for f in payload["findings"]):
        path.unlink()
        return head + ", payload removed"
    save(path, payload)
    return head + f", {len(denied)} back to the session"

def record(root: Path) -> str:
    """Three refusals, each of which has been a real bug: a finding nobody acted on is
    not a clean review; "no open payload" is a different question from "every finder
    ran"; and payloads disagreeing on the blob describe different content."""
    config = load_config(root)
    verified: dict[str, dict[str, tuple]] = {}
    pending: dict[str, list[str]] = {}
    for path, payload in read_payloads(root):
        if path.suffix == ".verified":
            verified.setdefault(payload["file"], {})[payload["agent"]] = (path, payload)
        else:
            pending.setdefault(payload["file"], []).append(path.name)
    accepted, consumed, lines = {}, [], []
    limit, history = convergence(config)["max_rounds"], load_history(root)
    ledger = load_ledger(root)
    for rel in sorted(verified):
        got = verified[rel]
        missing = [a for a in finders_for(rel, config) if a not in got]
        blobs = {p["blob"] for _, p in got.values()}
        if not (root / rel).is_file():
            lines.append(f"  skipped {rel}: no longer on disk")
        elif rel in pending:
            lines.append(f"  refused {rel}: {len(pending[rel])} payload(s) awaiting"
                         f" action — {', '.join(sorted(pending[rel]))}")
        elif missing:
            lines.append(f"  refused {rel}: missing {', '.join(missing)}")
        elif len(blobs) > 1:
            lines.append(f"  refused {rel}: finders disagree on the blob"
                         f" ({', '.join(sorted(b[:8] for b in blobs))}) — re-run the"
                         " whole set")
        elif unsettled := sorted(
                fid for fid, row in ledger.get(rel, {}).get("deferred", {}).items()
                if row.get("blob") not in blobs):
            # The file changed after these were deferred, and no payload has them.
            lines.append(f"  refused {rel}: {len(unsettled)} deferred finding(s) not"
                         f" settled at this content — {', '.join(unsettled)}")
        else:
            accepted[rel] = blobs.pop()
            consumed.extend(p for p, _ in got.values())
            lines.append(f"  recorded {rel} ({len(got)} finder(s),"
                         f" {file_round(history, rel)} of {limit} round(s))")

    def apply(led: dict) -> None:
        for target, blob in accepted.items():
            led.setdefault(target, {})["blob"] = blob
            led[target].setdefault("findings", {})

    if accepted:
        update_ledger(root, apply)
        for path in consumed:
            path.unlink(missing_ok=True)
        # A recorded file converged, so its next review starts at round 1. Its fixed
        # findings stay: a later review can contradict them.
        reset_rounds(root, list(accepted))
    return "\n".join([f"recorded {len(accepted)} file(s)", *lines]) + "\n"

def reset_rounds(root: Path, rels: list[str]) -> str:
    def clear(history: dict) -> None:
        for rel in rels:
            for key in ("rounds", "escalated", "asked"):
                history.get(key, {}).pop(rel, None)

    update_json(history_path(root), clear)
    return f"round count reset for {len(rels)} file(s)\n"

def escalate(root: Path, rel: str, now: str) -> str:
    """The session agrees with a finding in the last round. A fix needs one more
    round, and there is none, so the file goes to the owner. The mark is in a file,
    because a compacted session does not remember what it gave up on."""
    limit = convergence(load_config(root))["max_rounds"]
    if file_round(load_history(root), rel) < limit:
        raise ValueError(f"{rel} is not in the last round: fix the finding")
    update_json(history_path(root),
                lambda history: history.setdefault("escalated", {}).update({rel: now}))
    return f"escalated {rel} to the owner\n"

def close_proposals(root: Path, ids: list[str], every: bool) -> str:
    """The owner decided on these: the rule is written, or it is declined.

    `every` also sets the count of resolved findings to zero. The owner changed the
    rules, so the share of findings with no rule starts again.
    """
    closed = []

    def drop(led: dict) -> None:
        for entry in led.values():
            for fid in (list(entry.get("proposals", {})) if every else ids):
                if entry.get("proposals", {}).pop(fid, None) is not None:
                    closed.append(fid)
            if entry.get("proposals") == {}:
                del entry["proposals"]
            if every:
                entry.pop("resolved", None)

    update_ledger(root, drop)
    if missing := sorted(set(ids) - set(closed)):
        return f"closed {len(closed)} proposal(s); not found: {', '.join(missing)}\n"
    return f"closed {len(closed)} proposal(s)\n"

def reopened(ledger: dict, rel: str, agent: str, blob: str) -> list[dict]:
    """The deferred findings of this finder, as open findings of a new round.

    A deferred finding is postponed to the next change of the file. Its `blob` is the
    content at which the session deferred it, so other content is that next change.
    The entry stays in the ledger until the session fixes the finding or a verifier
    upholds its rejection: a lost payload does not lose the finding. No `lines`: the
    ranges were true for the old content only, and the session uses `symbol`.
    """
    return [{"id": fid, "symbol": row.get("symbol", FILE_SCOPE), "lines": [],
             "severity": row.get("severity", "MINOR"), "count": 1,
             "summary": row.get("summary", ""), "fix": row.get("fix", ""),
             "basis": basis_of(str(row.get("summary", ""))), "status": "unverified",
             "carried": True, "look": 1}
            for fid, row in sorted(ledger.get(rel, {}).get("deferred", {}).items())
            if row.get("agent") == agent and row.get("blob") != blob]

def settle_deferred(entry: dict, ids) -> None:
    """The finding is fixed, or its rejection is upheld: it is not deferred now."""
    for fid in ids:
        entry.get("deferred", {}).pop(fid, None)
    if entry.get("deferred") == {}:
        del entry["deferred"]

def deferred_rows(ledger: dict, only: str | None = None,
                  agent: str | None = None) -> list[str]:
    """One block for each deferred finding, for the owner and for `known`."""
    return [f"[{fid}] {rel} — {row.get('agent', '?')} — {row.get('symbol', '?')}"
            f" ({row.get('severity', '?')})\n"
            f"    claim: {row.get('summary', '')}\n"
            f"    fix:   {row.get('fix', '')}\n"
            for rel in sorted(ledger) if only in (None, rel)
            for fid, row in sorted(ledger[rel].get("deferred", {}).items())
            if not agent or row.get("agent") == agent]

def deferred_section(ledger: dict) -> str:
    rows = deferred_rows(ledger)
    if not rows:
        return ""
    return "\n".join([f"DEFERRED FINDINGS: {len(rows)}. No round was left for a fix."
                      " Each one is an open finding again in the next review of its"
                      " file.", "", *rows])


# ------------------------------------------------------------------- queries

def earlier_looks(root: Path, rel: str, agent: str) -> str:
    """The findings that the earlier looks of this round logged, for the next look.

    Only the open payload at the current content: a finder gets no finding of an
    earlier round, and no finding that the session addressed.
    """
    path = payload_path(root, agent, rel, "unverified")
    if not path.is_file() or not (root / rel).is_file():
        return ""
    payload = json.loads(path.read_text(encoding="utf-8"))
    if (payload.get("blob") != write_blob(root, rel) or not payload.get("open")
            or not untouched(payload)):
        return ""
    lines = [f"this is look {payload['looks'] + 1} on {rel}. Earlier looks of this"
             " round reported the findings below — do not report these again:", ""]
    for item in payload["findings"]:
        spans = ", ".join(f"{a}-{b}" for a, b in item.get("lines", []))
        lines += [f"[look {item.get('look', 1)}] {item['symbol']}"
                  f" ({item['severity']}) lines {spans}",
                  f"    claim: {item['summary']}", ""]
    return "\n".join(lines)

def known(root: Path, rel: str, agent: str | None) -> str:
    """What a finder must not report again: the upheld rejections on the file, the
    deferred findings and, for a named finder, the findings of the earlier looks of
    this round."""
    earlier = earlier_looks(root, rel, agent) if agent else ""
    waiting = deferred_rows(load_ledger(root), rel, agent)
    held = "\n".join([f"deferred findings on {rel} — the session has them, do not"
                      " report these again:", "", *waiting]) if waiting else ""
    return upheld(root, rel, agent) + "".join("\n" + part
                                              for part in (held, earlier) if part)

def upheld(root: Path, rel: str, agent: str | None) -> str:
    rows = [r for r in rejections_for(load_ledger(root), rel)
            if not agent or r.get("agent") == agent]
    if not rows:
        return f"no upheld rejections on record for {rel}\n"
    current = write_blob(root, rel) if (root / rel).is_file() else None
    lines = [f"upheld rejections on {rel} — do not report these again:", ""]
    any_stale = False
    for row in rows:
        # The mark says only that the content changed. The changed line is usually not
        # the line of the ruling, so the ruling stays in force while its reason is true.
        stale = "" if not current or row.get("blob") == current else \
            " STALE (the file changed after this ruling)"
        any_stale = any_stale or bool(stale)
        lines += [f"[{row['id']}] {row.get('agent', '?')} — "
                  f"{row.get('symbol', '?')} ({row.get('severity', '?')}){stale}",
                  f"    claim:    {row.get('summary', '')}",
                  f"    session:  {row.get('session_reason', '')}",
                  f"    upheld:   {row.get('verifier_reason', '')}"]
        if row.get("rule"):
            lines.append(f"    proposed: {row['rule']}")
        lines.append("")
    if any_stale:
        lines += ["`STALE` shows only that the file changed. If the upheld reason is"
                  " still true for the current code, do not report the finding.", ""]
    return "\n".join(lines)

def show(root: Path, fid: str) -> tuple[str, dict] | None:
    """Ids exist so one agent can name a finding and another read it, instead of the
    first restating the whole thing in a result the main session pays to read."""
    for path, payload in read_payloads(root):
        for item in payload.get("findings", []):
            if str(item.get("id")) == fid:
                return f"{path.name} ({payload['file']})", item
    ledger = load_ledger(root)
    for rel in sorted(ledger):
        for key in ("findings", "deferred"):
            if (hit := ledger[rel].get(key, {}).get(fid)) is not None:
                return f"ledger ({rel})", {"id": fid, **hit}
    return None

def fixed_history(root: Path, rel: str) -> str:
    """For the session only. A finder that reads the findings of an earlier round
    stops being a fresh look at the file, so the finder contract gives it no call to
    this."""
    rows = load_history(root).get("fixed", {}).get(rel, {})
    if not rows:
        return f"no fixed findings in the history of {rel}\n"
    lines = [f"fixed findings on {rel} — session only, never give these to a finder:",
             ""]
    for fid, row in sorted(rows.items(), key=lambda kv: (kv[1].get("at", ""), kv[0])):
        lines += [f"[{fid}] {row.get('agent', '?')} — {row.get('symbol', '?')}"
                  f" (round {row.get('round', '?')})",
                  f"    claim: {row.get('summary', '')}",
                  f"    fix:   {row.get('fix', '')}", ""]
    return "\n".join(lines)

def no_rule_count(root: Path) -> tuple[int, int]:
    """(findings with no rule, all findings), from the ledger plus the findings that
    the session has not resolved yet.

    The ledger has the count after the payloads are deleted: `resolved` is each
    finding that a session addressed, and `proposals` keeps those with no rule until
    the owner closes them. A finding with `prior` was counted when it was rejected.
    """
    ledger = load_ledger(root)
    total = sum(entry.get("resolved", 0) for entry in ledger.values())
    bare = sum(1 for entry in ledger.values()
               for row in entry.get("proposals", {}).values() if cites_no_rule(row))
    for _, payload in read_payloads(root, (".unverified",)):
        waiting = [f for f in payload["findings"]
                   if f.get("status") == "unverified" and "prior" not in f
                   and not f.get("carried")]
        total += len(waiting)
        bare += sum(1 for f in waiting if cites_no_rule(f))
    return bare, total

def owed_looks(rel: str, payloads: list[tuple], config: dict, history: dict,
               current: str | None) -> list[tuple[str, int, int]]:
    """`(finder, look number, tries)` for each finder that owes a look on the file.

    Look 1 starts a round for a finder with no payload at the current content. A
    later look is owed while the last look found a new finding and a look remains.
    No look is owed after the session marked a finding, or while an open payload is
    about other content: the fixer has the file then. `tries` is how often `looks`
    asked for this look.
    """
    if current is None or rel in history.get("escalated", {}):
        return []
    if any(p["blob"] != current or not untouched(p)
           for path, p in payloads if path.suffix == ".unverified"):
        return []
    here = {p["agent"]: p for _, p in payloads if p["blob"] == current}
    rounds = history.get("rounds", {}).get(rel, {})
    asked = history.get("asked", {}).get(rel, {})
    limit, owed = convergence(config)["max_rounds"], []
    for agent in finders_for(rel, config):
        if agent not in here:
            look = 1 if rounds.get(agent, 0) < limit else 0
        else:
            look = here[agent].get("looks", 1) + 1 if here[agent].get("open") else 0
        if look:
            ask = asked.get(agent, {})
            owed.append((agent, look, ask.get("tries", 0)
                         if ask.get("key") == f"{current}:{look}" else 0))
    return owed

def looks(root: Path, every: bool, limit: int) -> str:
    """The looks to start now, one line each, for a maximum of `limit` agents.

    The script and not the session decides who looks again: a session that counts
    looks loses the count when its context is compacted. Each line that it prints
    counts as one try. A look that no agent logs is printed again, and after
    `LOOK_ATTEMPTS` tries `status` gives the file to the owner.
    """
    config, history, ledger = load_config(root), load_history(root), load_ledger(root)
    by_file: dict[str, list[tuple]] = {}
    for path, payload in read_payloads(root):
        by_file.setdefault(payload["file"], []).append((path, payload))
    started = {*by_file, *history.get("rounds", {})}
    names = sorted({*tracked_in_scope(root, config["scope"]), *started})
    blobs = worktree_blobs(root, names)
    rows = [(rel, agent, look) for rel in names
            if every or rel in started or owes_review(ledger.get(rel), blobs.get(rel))
            for agent, look, tries in owed_looks(rel, by_file.get(rel, []), config,
                                                 history, blobs.get(rel))
            if tries < LOOK_ATTEMPTS]
    if not rows:
        return "no look is owed\n"
    wave = rows[:max(1, limit)]

    def note(changed: dict) -> None:
        for rel, agent, look in wave:
            asked = changed.setdefault("asked", {}).setdefault(rel, {})
            key = f"{blobs[rel]}:{look}"
            same = asked.get(agent, {}).get("key") == key
            asked[agent] = {"key": key,
                            "tries": asked[agent]["tries"] + 1 if same else 1}

    update_json(history_path(root), note)
    most = convergence(config)["max_looks"]
    return "\n".join([*(f"{root / rel}\t{agent}\tlook {look} of {most}"
                        for rel, agent, look in wave), "",
                      f"{len(wave)} of {len(rows)} owed look(s). Start one new agent"
                      " for each line. After each agent answered, run `ledger.py looks`"
                      " again."]) + "\n"

def file_verdict(root: Path, rel: str, payloads: list[tuple], config: dict,
                 history: dict) -> tuple[str, str] | None:
    """One verdict and one action for a file that is in review. Each condition is
    decided here, so that the session follows the line and does not read the ledger."""
    limit = convergence(config)["max_rounds"]
    number = file_round(history, rel)
    last = number >= limit
    where = f"round {number} of {limit}"
    current = (git(root, "hash-object", "--", rel).strip()
               if (root / rel).is_file() else None)
    opened = [p for path, p in payloads if path.suffix == ".unverified"]
    clean = [p for path, p in payloads if path.suffix == ".verified"]
    if rel in history.get("escalated", {}):
        return "ESCALATE FILE", (f"({where}) the session agrees with a finding and"
                                 " no round remains for the fix.")
    owed = owed_looks(rel, payloads, config, history, current)
    if stuck := [(agent, look) for agent, look, tries in owed
                 if tries >= LOOK_ATTEMPTS]:
        return "ESCALATE FILE", (f"({where}) no agent logged look {stuck[0][1]} of"
                                 f" {stuck[0][0]} after {LOOK_ATTEMPTS} tries.")
    if owed and any(p["blob"] == current for _, p in payloads):
        return "LOOK", (f"({where}) {len(owed)} finder(s) owe a look. Do not address a"
                        " finding on this file yet. Run `ledger.py looks` and start"
                        " one new agent for each line.")
    if owed:
        return "RERUN", RERUN_ACTION.format(where=where)
    if opened:
        findings = [f for p in opened for f in p["findings"]]
        waiting = [f for f in findings if f.get("status") == "unverified"]
        rejected = sum(1 for f in findings if f.get("status") == "rejected")
        # A denied finding that is not MAJOR can be deferred: the `LAST ROUND` line.
        if last and any("prior" in f and f["severity"] == "MAJOR" for f in waiting):
            return "ESCALATE FILE", (f"({where}) a verifier denied a rejection and"
                                     " no round remains for the fix.")
        if last and any(p["blob"] != current for p in opened):
            return "ESCALATE FILE", (f"({where}) the file changed after the last"
                                     " round and no round remains for the review.")
        if waiting and last:
            return "LAST ROUND", (
                f"({where}, {len(waiting)} finding(s)) Do not edit this file. If each"
                " finding is false or contradicts an earlier fix, reject each one with"
                " `ledger.py resolve`. If you agree with a finding that is not MAJOR,"
                " defer it to the next review of the file with `ledger.py resolve"
                " --defer <id>`. If you agree with a MAJOR finding, run"
                f" `ledger.py escalate {rel}`.")
        if waiting:
            return "FIX", (f"({where}, {len(waiting)} finding(s)) Fix or reject each"
                           " finding, then run `ledger.py resolve` on each payload.")
        return "VERIFY", (f"({where}) {rejected} rejection(s) wait for a verifier."
                          " Run `ledger.py batches` and start the verifiers.")
    agents = {p["agent"] for p in clean if p["blob"] == current}
    if current and all(a in agents for a in finders_for(rel, config)):
        return "RECORD", f"({where}) The review is clean. Run `ledger.py record`."
    if not clean and not number:
        return None
    if last:
        return "ESCALATE FILE", (f"({where}) the file has no clean review at its"
                                 " current content and no round remains.")
    return "RERUN", RERUN_ACTION.format(where=where)

RERUN_ACTION = ("({where}) Run the formatters. Then run `ledger.py looks` and start one"
                " new agent for each line.")
ESCALATE_FILE_ACTION = ("Do not edit this file and do not run a finder on it. Give this"
                        " line and the findings below it to the owner. Continue with"
                        " the other files.")

def status(root: Path) -> str:
    """What the session does next, as a verdict. The first line is `VERDICT: DONE`,
    `VERDICT: CONTINUE`, or `VERDICT: ESCALATE`. Each line after it is one action."""
    config, history = load_config(root), load_history(root)
    limits = convergence(config)
    by_file: dict[str, list[tuple]] = {}
    for path, payload in read_payloads(root):
        by_file.setdefault(payload["file"], []).append((path, payload))
    for rel in [*history.get("rounds", {}), *history.get("escalated", {})]:
        by_file.setdefault(rel, [])
    # A file that changed after a finding was deferred owes a review: its deferred
    # findings are open again, and the first look of the review brings them back.
    ledger = load_ledger(root)
    held_in = [rel for rel in ledger
               if ledger[rel].get("deferred") and (root / rel).is_file()]
    for rel, blob in worktree_blobs(root, held_in).items():
        if any(row.get("blob") != blob for row in ledger[rel]["deferred"].values()):
            by_file.setdefault(rel, [])
    actions, stops = [], []
    for rel in sorted(by_file):
        verdict = file_verdict(root, rel, by_file[rel], config, history)
        if verdict is None:
            continue
        if verdict[0] == "ESCALATE FILE":
            stops.append(f"ESCALATE FILE {rel}: {verdict[1]} {ESCALATE_FILE_ACTION}")
            stops += [f"    [{f['id']}] {p['agent']} — {f['symbol']}: {f['summary'][:160]}"
                      for path, p in by_file[rel] if path.suffix == ".unverified"
                      for f in p["findings"]
                      if f.get("status") not in ("fixed", "deferred")]
        else:
            actions.append(f"{verdict[0]} {rel}: {verdict[1]}")
    bare, total = no_rule_count(root)
    if total >= limits["no_rule_min_findings"] and bare >= limits["no_rule_share"] * total:
        stops.append(
            f"ESCALATE RULES: {bare} of {total} finding(s) ({bare / total:.0%}) cite no"
            f" rule. The limit is {limits['no_rule_share']:.0%}. Finish the files of"
            " this batch. Do not start a new batch (`ledger.py plan`) before the owner"
            " answers. Give this line and the output of `ledger.py proposals` to the"
            " owner.")
    # For the owner. A deferred finding changes no verdict. It is an action (`FIX`)
    # when `log` opens it again in the next review of its file.
    held = deferred_section(ledger)
    held = "\n" + held if held else ""
    if stops:
        head = ["VERDICT: ESCALATE",
                "Do each action below. Give each ESCALATE line to the owner word for"
                " word."]
    elif actions:
        head = ["VERDICT: CONTINUE", "No stop rule applies. Do each action below."]
    else:
        return ("VERDICT: DONE\nNo file is in review and no stop rule applies."
                " Nothing to do.\n" + held)
    return "\n".join([*head, "", *stops, *actions]) + "\n" + held

def proposals(root: Path) -> str:
    """Each finding with no rule that a session addressed, and each rule that a
    verifier suggested, until the owner closes it. All from the ledger."""
    ledger, bare, cited = load_ledger(root), [], []
    for rel in sorted(ledger):
        kept = ledger[rel].get("proposals", {})
        rows = [(fid, row, " > ".join(row.get("trail", [row.get("outcome", "?")])))
                for fid, row in sorted(kept.items())]
        # A ruling from before `proposals` existed is only in `findings`.
        rows += [(fid, row, "upheld")
                 for fid, row in sorted(ledger[rel].get("findings", {}).items())
                 if fid not in kept and (row.get("rule") or cites_no_rule(row))]
        for fid, row, trail in rows:
            lines = [f"[{fid}] {rel} — {row.get('agent', '?')} —"
                     f" {row.get('symbol', '?')}",
                     f"    finding:   {row.get('summary', '')}",
                     f"    addressed: {trail}"]
            if row.get("rule"):
                lines.append(f"    rule:      {row['rule']}")
            (bare if cites_no_rule(row) else cited).append("\n".join(lines) + "\n")
    held = deferred_section(ledger)
    if not bare and not cited:
        return "no findings with no rule and no suggested rules on record\n" + (
            "\n" + held if held else "")
    out = [f"FINDINGS WITH NO RULE: {len(bare)}. Each one is a candidate for a new"
           " rule. The owner decides.", "", *bare]
    if cited:
        out += [f"RULE CHANGES THAT A VERIFIER SUGGESTED: {len(cited)}", "", *cited]
    return "\n".join(out + ([held] if held else []))

def drop_stale(root: Path, files: list[str] | None) -> str:
    """Remove upheld findings from the ledger whose blob no longer matches the file."""
    ledger = load_ledger(root)
    targets = [relative(root, f) for f in files] if files else [
        rel for rel in ledger if ledger[rel].get("findings")
    ]
    present = [t for t in targets if (root / t).is_file()]
    if not present:
        return "no stale findings to remove\n"
    current_blobs = dict(zip(present, git(root, "hash-object", "--", *present).split()))
    to_drop: dict[str, list[str]] = {}
    for rel in targets:
        current = current_blobs.get(rel)
        if current is None:
            continue
        stale = [fid for fid, f in ledger.get(rel, {}).get("findings", {}).items()
                 if f.get("blob") != current]
        if stale:
            to_drop[rel] = stale
    if not to_drop:
        return "no stale findings to remove\n"

    def apply(led: dict) -> None:
        for rel, fids in to_drop.items():
            findings = led.get(rel, {}).get("findings", {})
            for fid in fids:
                findings.pop(fid, None)

    update_ledger(root, apply)
    lines = [f"dropped {sum(len(v) for v in to_drop.values())} stale finding(s):"]
    for rel, fids in sorted(to_drop.items()):
        for fid in fids:
            lines.append(f"  {rel}: {fid[:8]}")
    return "\n".join(lines) + "\n"


def plan(root: Path, every: bool) -> str:
    config = load_config(root)
    scoped = tracked_in_scope(root, config["scope"])
    ledger, blobs = load_ledger(root), worktree_blobs(root, scoped)
    open_rounds = {p["file"] for _, p in read_payloads(root)}
    return "".join(f"{rel}\t{','.join(finders_for(rel, config))}\n" for rel in scoped
                   if every or rel in open_rounds
                   or owes_review(ledger.get(rel), blobs.get(rel)))

def batches(root: Path) -> str:
    by_file: dict[str, list[Path]] = {}
    tier: dict[str, str] = {}
    for path, payload in read_payloads(root, (".unverified",)):
        rel = payload["file"]
        by_file.setdefault(rel, []).append(path)
        tier[rel] = "senior" if any(f.get("escalate")
                                    for f in payload.get("findings", [])) \
            else tier.get(rel, "middle")
    out = []
    for name in ("middle", "senior"):
        files = sorted(rel for rel, t in tier.items() if t == name)
        for i in range(0, len(files), BATCH_FILES):
            out.append(f"{name}\t" + " ".join(
                str(p) for rel in files[i:i + BATCH_FILES]
                for p in sorted(by_file[rel])) + "\n")
    return "".join(out)

def gate(root: Path) -> tuple[int, str]:
    config = load_config(root)
    rel = f"{QUALITY_DIR}/{LEDGER_FILE}"
    try:
        staged = json.loads(git(root, "show", f":{rel}"))
    except (subprocess.CalledProcessError, json.JSONDecodeError):
        staged = {}
    blobs = indexed_blobs(root)
    # Repo-wide, not staged-only: a file that changed and then stopped being touched
    # is exactly the one a staged-set check never asks about again.
    owing = [f for f in tracked_in_scope(root, config["scope"])
             if owes_review(staged.get(f), blobs.get(f))]
    findings = []
    if owing:
        more = f" (+{len(owing) - 8} more)" if len(owing) > 8 else ""
        findings.append(f"[unreviewed] {len(owing)} file(s) not reviewed at the content"
                        f" being committed: {', '.join(owing[:8])}{more}")
    if stale := sorted(p.name for p, _ in read_payloads(root, (".unverified",))):
        findings.append(f"[open-round] {len(stale)} payload(s) still awaiting action:"
                        f" {', '.join(stale[:5])}")
    if (root / rel).is_file() and subprocess.run(
            ["git", "diff", "--quiet", "--", rel], cwd=root).returncode != 0:
        findings.append(f"[ledger-unstaged] {rel}: changed but not staged — the review"
                        " would be lost")
    if not findings:
        return 0, ""
    lines = ["swarm-gate report:", *(f"  {f}" for f in findings)]
    if config.get("mode") != "enforce":
        lines.append(f"swarm-gate: advisory only (mode={config.get('mode')}).")
        return 0, "\n".join(lines) + "\n"
    lines.append("swarm-gate: blocking (mode=enforce). Run /swarm-review.")
    return 1, "\n".join(lines) + "\n"


# ----------------------------------------------------------------------- cli

def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="ledger.py", description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("log", help="finder records its findings for one file")
    p.add_argument("target")
    p.add_argument("--agent", required=True)
    p.add_argument("--findings", required=True, help="path to a JSON findings file")
    p = sub.add_parser("resolve", help="session marks each finding fixed or rejected")
    p.add_argument("payload")
    p.add_argument("--fixed", action="append", default=[], metavar="ID")
    p.add_argument("--reject", action="append", default=[], metavar="ID=REASON")
    p.add_argument("--escalate", action="append", default=[], metavar="ID")
    p.add_argument("--contradicts", action="append", default=[],
                   metavar="ID=EARLIER_ID",
                   help="the rejected finding objects to what an earlier fixed finding"
                        " asked for; the earlier finding is copied from the history")
    p.add_argument("--defer", action="append", default=[], metavar="ID",
                   help="last round only, not for a MAJOR finding: the session agrees"
                        " with the finding and postpones it to the next review of the"
                        " file")
    p = sub.add_parser("rule", help="verifier upholds or denies each rejection")
    p.add_argument("payload")
    p.add_argument("--verifier", required=True)
    p.add_argument("--uphold", action="append", default=[], metavar="ID=REASON")
    p.add_argument("--deny", action="append", default=[], metavar="ID=REASON")
    p.add_argument("--rule", action="append", default=[], metavar="ID=RULE",
                   help="propose a rule for the owner, on any ruling in this call")
    sub.add_parser("record", help="write the blob for files that came back clean")
    sub.add_parser("status", help="the verdict: what the session does next")
    p = sub.add_parser("looks", help="the looks to start now: one finder agent for"
                                     " each line")
    p.add_argument("--all", action="store_true", dest="every",
                   help="a full sweep: each in-scope file owes a look")
    p.add_argument("--limit", type=int, default=WAVE,
                   help="the most lines to print: the agents that can run together")
    p = sub.add_parser("history", help="fixed findings on a file, for the session")
    p.add_argument("--file", required=True)
    p = sub.add_parser("escalate", help="session gives a last-round file to the owner")
    p.add_argument("file")
    p = sub.add_parser("proposals", help="findings with no rule and suggested rules"
                                         " on record, for the owner")
    p.add_argument("--close", action="append", default=[], metavar="ID",
                   help="remove a proposal the owner decided on")
    p.add_argument("--close-all", action="store_true",
                   help="owner only: remove each proposal and start the count of"
                        " resolved findings again")
    p = sub.add_parser("reset-rounds",
                       help="after the owner decided on an escalated file")
    p.add_argument("files", nargs="+")
    p = sub.add_parser("known", help="upheld rejections on a file, for a finder")
    p.add_argument("--file", required=True)
    p.add_argument("--agent", default=None)
    p = sub.add_parser("show", help="resolve a finding id to the finding")
    p.add_argument("--id", required=True)
    p = sub.add_parser("plan", help="what owes a review, with each file's finder set")
    p.add_argument("--all", action="store_true", dest="every")
    sub.add_parser("batches", help="verifier batches, by tier")
    sub.add_parser("gate", help="CI check of the whole pull request")
    p = sub.add_parser("drop-stale",
                       help="remove upheld findings whose blob no longer matches the file")
    p.add_argument("files", nargs="*",
                   help="optional list of files; default: all files with upheld findings")
    return parser

def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    # Anchor the repo on whatever path this subcommand names; only the repo-wide
    # queries (plan, record, batches, gate, show) fall back to the caller's cwd.
    anchor = next((getattr(args, name) for name in ("target", "file", "payload")
                   if getattr(args, name, None)), None)
    root, now = repo_root(anchor), datetime.now(timezone.utc).isoformat()
    try:
        if args.cmd == "log":
            source = Path(args.findings)
            print(log(root, relative(root, args.target), args.agent,
                      json.loads(source.read_text(encoding="utf-8")), now))
            source.unlink(missing_ok=True)
        elif args.cmd == "resolve":
            path, payload = open_payload(args.payload)
            print(resolve(root, path, payload, set(args.fixed),
                          parse_pairs(args.reject, "reject"), set(args.escalate),
                          parse_pairs(args.contradicts, "contradicts"), now,
                          set(args.defer)))
        elif args.cmd == "rule":
            path, payload = open_payload(args.payload)
            print(rule(root, path, payload, parse_pairs(args.uphold, "uphold"),
                       parse_pairs(args.deny, "deny"), parse_pairs(args.rule, "rule"),
                       args.verifier, now))
        elif args.cmd == "record":
            print(record(root), end="")
        elif args.cmd == "status":
            print(status(root), end="")
        elif args.cmd == "looks":
            print(looks(root, args.every, args.limit), end="")
        elif args.cmd == "history":
            print(fixed_history(root, relative(root, args.file)), end="")
        elif args.cmd == "proposals":
            print(close_proposals(root, args.close, args.close_all)
                  if args.close or args.close_all else proposals(root), end="")
        elif args.cmd == "escalate":
            print(escalate(root, relative(root, args.file), now), end="")
        elif args.cmd == "reset-rounds":
            print(reset_rounds(root, [relative(root, f) for f in args.files]), end="")
        elif args.cmd == "known":
            print(known(root, relative(root, args.file), args.agent), end="")
        elif args.cmd == "show":
            if (hit := show(root, args.id)) is None:
                raise ValueError(f"no finding {args.id} in any payload or the ledger")
            print(f"found in {hit[0]}\n{json.dumps(hit[1], indent=2)}")
        elif args.cmd == "plan":
            print(plan(root, args.every), end="")
        elif args.cmd == "batches":
            print(batches(root), end="")
        elif args.cmd == "drop-stale":
            print(drop_stale(root, args.files or None), end="")
        elif args.cmd == "gate":
            code, out = gate(root)
            print(out, end="")
            return code
    except (OSError, ValueError, KeyError, json.JSONDecodeError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
