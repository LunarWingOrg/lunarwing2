#!/usr/bin/env python3
"""Harness-agnostic helpers for the open-MR review loop (see ../REVIEW-RUNBOOK.md).

Subcommands:
  init                   create an empty state file (first run on a fresh checkout)
  status                 open MRs against the target vs the state file (NEW/CHANGED/UNCHANGED)
  jobs PIPELINE          job counts and every non-success job of one pipeline
  post IID FILE          post a staged note file as a new discussion thread on an MR
  note-id IID NOTE_ID    record a note id in the state file by hand
  merge-state FRAGMENT   merge a run fragment (mrs, runs_entry, scalars) into the state file
  prefix [N]             print the next N review prefixes (does not consume them)
  idle                   bounded idle-time prodding phase when the queue is empty (runbook 4.7)
  idle --phase ID --close OUTCOME
                         record the result for that phase (omit --phase only for a legacy ID-less phase)

`status` is read-only and hands the common loop its next action before it waits:
the scope, the concrete question, where to start, the capped deadline and when the
next check is due. `--cutoff` (or $REVIEW_CUTOFF) is the run's active cutoff: every
idle phase ends at the earlier of its own timebox and that cutoff.

Only the Python standard library is used. GitLab access needs GITLAB_TOKEN, or
GITLAB_TOKEN_FILE naming a file that holds the token (a bare token or a KEY=value line).
Nothing here ever prints the token.
"""

import argparse
import fcntl
import json
import os
import re
import shlex
import sys
import urllib.error
import urllib.parse
import urllib.request
from collections import Counter
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
STATE_DEFAULT = HERE.parent / "open-mr-review-state.json"
URL_DEFAULT = os.environ.get("GITLAB_URL", "https://git.lunarwing.org")
PROJECT_DEFAULT = os.environ.get("GITLAB_PROJECT", "lunarwing/lunarwing2")
# The release branch under review. It moves at every release: bump it in the same
# change that opens the next release branch (runbook 4.5), or `status` on defaults
# reports "to review: none" while the open MRs sit on the new branch.
TARGET_DEFAULT = os.environ.get("REVIEW_TARGET", "aragents/kimil00p/v2.2.7.0")
# `status` warns when the target's head is this much older than master's.
STALE_TARGET_DAYS = 7


def iso(moment):
    return moment.strftime("%Y-%m-%dT%H:%M:%SZ")


def now_iso():
    return iso(datetime.now(timezone.utc))


def short(sha):
    return (sha or "")[:9]


def die(msg, code=1):
    print(f"error: {msg}", file=sys.stderr)
    sys.exit(code)


# ---------------------------------------------------------------- GitLab API


def load_token():
    tok = os.environ.get("GITLAB_TOKEN", "").strip()
    if tok:
        return tok
    path = os.environ.get("GITLAB_TOKEN_FILE", "").strip()
    if not path:
        die("set GITLAB_TOKEN, or GITLAB_TOKEN_FILE naming a file that holds only the token")
    try:
        lines = [ln.strip() for ln in Path(path).expanduser().read_text().splitlines() if ln.strip()]
    except OSError as exc:
        die(f"cannot read GITLAB_TOKEN_FILE: {exc.strerror}")
    if not lines:
        die("GITLAB_TOKEN_FILE is empty")
    tok = lines[-1]
    if "=" in tok:  # tolerate `export GITLAB_TOKEN=...` style files
        tok = tok.split("=", 1)[1]
    return tok.strip().strip("'\"")


class Api:
    def __init__(self, url, project):
        self.base = url.rstrip("/") + "/api/v4/projects/" + urllib.parse.quote(project, safe="")
        self.token = load_token()

    def call(self, method, path, params=None, data=None):
        url = self.base + path
        if params:
            url += "?" + urllib.parse.urlencode(params)
        body = urllib.parse.urlencode(data).encode() if data else None
        req = urllib.request.Request(url, data=body, method=method)
        req.add_header("PRIVATE-TOKEN", self.token)
        if body is not None:
            req.add_header("Content-Type", "application/x-www-form-urlencoded")
        try:
            with urllib.request.urlopen(req, timeout=60) as resp:
                return json.load(resp)
        except urllib.error.HTTPError as exc:
            detail = exc.read(400).decode("utf-8", errors="replace")
            die(f"{method} {path} -> HTTP {exc.code}: {detail}")
        except urllib.error.URLError as exc:
            die(f"{method} {path} -> {exc.reason}")

    def get(self, path, **params):
        return self.call("GET", path, params or None)

    def post(self, path, **data):
        return self.call("POST", path, None, data)

    def branch_commit(self, name):
        return self.get("/repository/branches/" + urllib.parse.quote(name, safe=""))["commit"]

    def branch_head(self, name):
        return self.branch_commit(name)["id"]


def _open_mrs_pass(api, per_page, max_pages):
    """Read up to the first short page, keeping one row and its review inputs per MR."""
    by_iid, snapshot = {}, {}
    for page in range(1, max_pages + 1):
        rows = api.get("/merge_requests", state="opened", per_page=per_page, page=page)
        if not isinstance(rows, list):
            die("unexpected answer from /merge_requests: not a list of merge requests")
        for mr in rows:
            iid = mr["iid"]
            draft = bool(mr.get("draft") or mr.get("work_in_progress"))
            inputs = (mr["target_branch"], draft, mr.get("sha"))
            if iid in snapshot and snapshot[iid] != inputs:
                die(f"open MR inventory changed while reading !{iid}; retry the listing")
            snapshot[iid] = inputs
            by_iid[iid] = mr
        if len(rows) < per_page:
            return list(by_iid.values()), snapshot, page
    die(f"/merge_requests did not end within {max_pages} pages: the inventory is incomplete")


def open_mrs_all(api, per_page=100, max_pages=50):
    """Verify a paginated inventory before `status` or `idle` trusts it (WI#1348).

    Closing an MR on an earlier page can pull an unread row onto that page
    without leaving a duplicate. Even an empty page two needs a second pass.
    """
    rows, snapshot, pages = _open_mrs_pass(api, per_page, max_pages)
    if pages > 1:
        rows, check, _ = _open_mrs_pass(api, per_page, max_pages)
        if check != snapshot:
            die("open MR inventory changed between listings; retry the listing")
    return rows


# ---------------------------------------------------------------- state file


EMPTY_STATE = {"last_run": 0, "next_prefix": "AA", "mrs": {}, "runs": [],
               "target_heads": {}, "previous_reports": []}


def load_state(path, missing_ok=False):
    """Read the state file. With missing_ok a missing file reads as None (only `status` asks for that)."""
    try:
        return json.loads(Path(path).read_text())
    except FileNotFoundError:
        if missing_ok:
            return None
        die(f"state file not found: {path} (a fresh checkout has none: create it with `review.py init`)")
    except json.JSONDecodeError as exc:
        die(f"state file is not valid JSON: {exc}")


def save_state(path, state):
    path = Path(path)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(state, indent=2, ensure_ascii=False) + "\n")
    os.replace(tmp, path)


@contextmanager
def state_lock(path):
    """Lock a stable sibling: save_state replaces the ledger's inode on each write."""
    try:
        with open(f"{path}.lock", "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            yield
    except OSError as exc:
        die(f"cannot update {path}: {exc.strerror}")


@contextmanager
def edit_state(path, *, dry_run=False):
    """Reload under the writer lock and save only on success. Keep API calls outside."""
    if dry_run:
        yield load_state(path)
        return
    with state_lock(path):
        state = load_state(path)
        yield state
        save_state(path, state)


def record_note(state_path, iid, note_id, created_at, head_sha=None):
    with edit_state(state_path) as state:
        entry = state.setdefault("mrs", {}).setdefault(str(iid), {})
        ids = entry.setdefault("posted_note_ids", [])
        if note_id not in ids:
            ids.append(note_id)
        if not entry.get("posted_note_id"):
            entry["posted_note_id"] = note_id
        entry["posted_at"] = created_at
        if head_sha:
            # A CI addendum (`--any-head`) leaves the recorded head alone, so
            # a push after the review still shows as CHANGED in `status`.
            entry["head_sha"] = head_sha
    print(f"state: !{iid} posted_note_ids={ids} posted_at={created_at}")


def next_prefix(prefix):
    """AA, AB, ... AZ, BA, ... ZZ, AAA, AAB, ...: the sequence never ends and never repeats."""
    if (not isinstance(prefix, str) or len(prefix) < 2
            or not prefix.isascii() or not prefix.isalpha() or not prefix.isupper()):
        die(f"next_prefix in the state file is not two or more capital letters: {prefix!r}")
    letters = list(prefix)
    for pos in range(len(letters) - 1, -1, -1):
        if letters[pos] != "Z":
            letters[pos] = chr(ord(letters[pos]) + 1)
            return "".join(letters)
        letters[pos] = "A"
    return "A" * (len(prefix) + 1)


def release_family(branch):
    """`aragents/kimil00p/v2.2.7.0` -> `aragents/kimil00p/`; a branch without a slash has no family."""
    return branch.rsplit("/", 1)[0] + "/" if "/" in branch else None


def target_warnings(target, target_date, master_date, out_of_scope):
    """Reasons to doubt that `target` is still the release branch under review.

    target_date and master_date are the committed dates (ISO 8601) of the two heads;
    out_of_scope is the list of open MRs that `status` did not count. A stale default
    target is silent otherwise: the run reads "to review: none" and posts nothing.
    """
    warnings = []
    family = release_family(target)
    elsewhere = Counter(
        mr["target_branch"] for mr in out_of_scope
        if family and mr["target_branch"] != target and mr["target_branch"].startswith(family)
        and not (mr.get("draft") or mr.get("work_in_progress"))
    )
    for branch, count in sorted(elsewhere.items()):
        warnings.append(f"{count} open non-draft MR(s) target {branch}, not the review target {target}: "
                        "is the target stale? (set REVIEW_TARGET or pass --target)")
    try:
        behind = datetime.fromisoformat(master_date) - datetime.fromisoformat(target_date)
    except (TypeError, ValueError):
        behind = None
    if behind is not None and behind.days >= STALE_TARGET_DAYS:
        warnings.append(f"the head of {target} is {behind.days} days older than master's: "
                        "is the target stale? (set REVIEW_TARGET or pass --target)")
    return warnings


# ---------------------------------------------------------------- commands


def cmd_init(args):
    path = Path(args.state)
    with state_lock(path):
        if path.exists():
            die(f"refused: {path} exists; `init` never overwrites a state file", 3)
        save_state(path, EMPTY_STATE)
    print(f"created {path}: last_run=0 next_prefix=AA (never commit this file)")


def review_rows(api, known, target, open_mrs):
    """The in-scope open MRs against the state file, and the out-of-scope ones.

    `known` is the state file's `mrs` mapping; an MR whose recorded head equals its
    head is UNCHANGED, a different one is CHANGED, an unrecorded one is NEW.
    """
    rows, other = [], []
    for mr in open_mrs:
        if mr["target_branch"] != target or mr.get("draft") or mr.get("work_in_progress"):
            other.append(mr)
            continue
        full = api.get(f"/merge_requests/{mr['iid']}")
        prev = known.get(str(mr["iid"])) or {}
        prev_head = prev.get("head_sha")
        if not prev_head:
            status = "NEW"
        elif prev_head == full["sha"]:
            status = "UNCHANGED"
        else:
            status = "CHANGED"
        pipe = full.get("head_pipeline") or {}
        rows.append({
            "iid": int(mr["iid"]),
            "status": status,
            "head": full["sha"],
            "known_head": prev_head,
            "prefix": prev.get("prefix"),
            "posted_run": prev.get("posted_run"),
            "notes": prev.get("posted_note_ids") or [],
            "merge_status": full.get("detailed_merge_status"),
            "pipeline": pipe.get("id"),
            "pipeline_status": pipe.get("status"),
            "author": mr["author"]["username"],
            "source": mr["source_branch"],
            "title": mr["title"],
            "updated": mr["updated_at"],
        })
    rows.sort(key=lambda r: -r["iid"])
    return rows, other


def idle_status(args, state, todo, warnings, now):
    """Read-only instructions for the caller. Review work always preempts a wait or offer."""
    cutoff = idle_cutoff(args)
    ended = cutoff is not None and cutoff <= now
    current = open_idle(state)
    expired = bool(current) and phase_expired(current, now)
    if current:
        outcome = suggested_outcome(expired, todo, warnings, ended)
        deadline = to_utc(current.get("deadline"))
        stop = cutoff if cutoff and (deadline is None or cutoff < deadline) else deadline
        current = {**current, "stop_at": iso(stop) if stop else None,
                   "close_argv": close_argv(args, cutoff, current, outcome)}
    wait = offer = None
    if not todo and not warnings and not ended and (not current or expired):
        wait = idle_wait_until(state, now, cutoff)
        if wait is None:
            offer = idle_offer(args, next_scope(state.get("idle") or []), now, cutoff)
    return {"idle": current, "idle_expired": expired, "next_due": iso(wait) if wait else None,
            "next_action": offer}


def suggested_outcome(expired, todo, warnings, ended):
    if expired:
        return "expired: nothing recorded"
    if todo:
        return f"interrupted: review needed for !{todo[0]}"
    if warnings:
        return "interrupted: inventory warning"
    if ended:
        return "interrupted: run cutoff reached"
    return "<outcome>"


def status_report(view, warnings, idle):
    """The `--json` document: the queue, the open phase and the next action."""
    return {"checked_at": now_iso(), "target": view["target"], "heads": view["heads"],
            "last_run": view["state"].get("last_run"), "next_prefix": view["state"].get("next_prefix"),
            "warnings": warnings, **idle,
            "mrs": view["rows"],
            "out_of_scope": [{"iid": int(m["iid"]), "target": m["target_branch"],
                              "source": m["source_branch"], "draft": bool(m.get("draft"))}
                             for m in view["other"]]}


def print_status_table(view, warnings, todo, idle):
    """The text report: state line, heads, open phase, warnings, the table, the offer."""
    state, heads, rows, other = view["state"], view["heads"], view["rows"], view["other"]
    print(f"{now_iso()}  state: last_run={state.get('last_run')} next_prefix={state.get('next_prefix')}")
    print(f"target {view['target']} {short(heads[view['target']])}   master {short(heads['master'])}")
    current = idle["idle"]
    if current:
        if idle["idle_expired"]:
            print(f"NOTICE: idle phase {current.get('id', '-')} ({current.get('scope')}) passed its deadline "
                  f"{current.get('deadline')}; close it or let the next opening record expiry")
        else:
            print(f"idle phase open: {current.get('scope')} (phase {current.get('id', '-')}, started "
                  f"{current.get('start')}, stop by {current['stop_at'] or current.get('deadline')})")
        print("close:", shlex.join(current["close_argv"]))
    for warning in warnings:
        print(f"WARNING: {warning}")
    print(f"{'IID':<6}{'STATUS':<11}{'HEAD':<11}{'KNOWN':<11}{'PFX':<5}{'RUN':<5}{'MERGE':<13}"
          f"{'PIPELINE':<16}{'AUTHOR':<12}SOURCE | TITLE")
    for r in rows:
        pipe = f"{r['pipeline']} {r['pipeline_status']}" if r["pipeline"] else "-"
        print(f"{r['iid']:<6}{r['status']:<11}{short(r['head']):<11}{short(r['known_head']) or '-':<11}"
              f"{r['prefix'] or '-':<5}{r['posted_run'] or '-':<5}{r['merge_status'] or '-':<13}"
              f"{pipe:<16}{r['author']:<12}{r['source']} | {r['title'][:60]}")
    print(f"to review: {', '.join('!' + str(i) for i in todo) or 'none'}  "
          f"(open against target: {len(rows)})")
    print_out_of_scope(other)
    if idle["next_due"]:
        print(f"wait until {idle['next_due']} or a watcher alert, then run status again")
    if idle["next_action"]:
        print_idle_offer(idle["next_action"])


def print_out_of_scope(other):
    if not other:
        return
    desc = []
    for m in other:
        tag = " draft" if m.get("draft") else ""
        tag += " inttest" if m["source_branch"].startswith("sweetiebot/test-") else ""
        desc.append(f"!{m['iid']} -> {m['target_branch']} ({m['source_branch']}{tag})")
    print("out of scope: " + "; ".join(desc))


def cmd_status(args):
    check_idle_url(args.url)
    api = Api(args.url, args.project)
    state = load_state(args.state, missing_ok=True)
    state_missing = state is None
    if state_missing:
        state = {}
    commits = {name: api.branch_commit(name) for name in (args.target, "master")}
    heads = {name: commit["id"] for name, commit in commits.items()}
    rows, other = review_rows(api, state.get("mrs", {}), args.target, open_mrs_all(api))
    warnings = target_warnings(args.target, commits[args.target].get("committed_date"),
                               commits["master"].get("committed_date"), other)
    if state_missing:
        warnings.append(f"state file not found ({args.state}): every open MR shows as NEW; "
                        "create it with `review.py init` before the first run")
    todo = [r["iid"] for r in rows if r["status"] != "UNCHANGED"]
    idle = idle_status(args, state, todo, warnings, datetime.now(timezone.utc))
    view = {"target": args.target, "state": state, "heads": heads, "rows": rows, "other": other}
    if args.json:
        print(json.dumps(status_report(view, warnings, idle), indent=2))
        return
    print_status_table(view, warnings, todo, idle)


# ---------------------------------------------------------------- idle-time phase

# What one bounded idle check may look at. One scope per phase; without --scope the
# rotation follows the number of phases already recorded, so a long run does not
# prod the same thing twice in a row. Every scope is read-only.
IDLE_SCOPES = {
    "tooling": ("the review lane's own tooling and runbook (docs/reviews/tools/, REVIEW-RUNBOOK.md): "
                "a statement that does not hold against the tree, a path the tools do not cover, "
                "a hazard that cost a run and is not written down"),
    "docs": ("a tracked document outside docs/reviews: a claim the tree at the target's head "
             "contradicts, a relative link or anchor that does not resolve, a command that no "
             "longer exists"),
    "items": ("the open work items of this project: a premise that no longer holds at the target's "
              "head, an acceptance box that is already met, a finding filed twice"),
    "ci": ("the latest pipelines on the target and on master: a standing red that no open work item "
           "owns, an infrastructure failure the runbook does not name"),
}

# The idle offer: the same task in the shape a review gets, plus the concrete question
# and the starting reference the common loop needs to begin without being told to.
# (question, starting reference, what a quiet check has to name as its evidence)
IDLE_PROMPTS = {
    "tooling": ("Which statement of the runbook does the tree at the target's head contradict?",
                "docs/reviews/REVIEW-RUNBOOK.md 4.1-4.7, read against docs/reviews/tools/review.py",
                "the file:line of every 4.x step you checked"),
    "docs": ("Which tracked document outside docs/reviews names a command or a link that does not "
             "resolve at the target's head?",
             "the docs/ files touched by the last ten commits of the target",
             "the documents and the commands you checked"),
    "items": ("Which open work item states a premise that no longer holds at the target's head, or "
              "an acceptance box that is already met?",
              "GET /issues?state=opened&per_page=100, newest first",
              "the work item numbers you read"),
    "ci": ("Is there a standing red on the target or on master that no open work item owns?",
           "GET /pipelines?ref=<target>&per_page=20 and the same for master",
           "the pipeline ids you read"),
}

# How long the loop waits before the next quiet check, the check `status` offers, and the
# longest timebox any single phase may take.
IDLE_CADENCE_MINUTES = 20
IDLE_OFFER_MINUTES = 15
IDLE_MAX_MINUTES = 30

# A number alone could just be a year. A quiet result or stop needs a description.
EVIDENCE = re.compile(r"\w+\.\w+:\d+|#\d+\b|\bpipeline\s+(?:id\s+)?\d+\b|https?://\S+", re.IGNORECASE)
OUTCOME_PREFIX = re.compile(r"^(?:(?:interrupted|expired)\s*:|(?:quiet|nothing found|no findings?)\b)",
                            re.IGNORECASE)


def open_idle(state):
    """Return the last unclosed phase, including one still awaiting an expiry record."""
    for entry in reversed(state.get("idle") or []):
        if isinstance(entry, dict) and not entry.get("closed_at") and not entry.get("expired"):
            return entry
    return None


def phase_expired(entry, now):
    """Check the recorded deadline without changing the ledger."""
    deadline = to_utc(entry.get("deadline"))
    return deadline is not None and deadline <= now


def next_scope(phases):
    """The scope the rotation hands out next: it follows the phases already recorded."""
    return list(IDLE_SCOPES)[len(phases) % len(IDLE_SCOPES)]


def idle_cutoff(args):
    """The run's active cutoff as a datetime, or None when the run names none."""
    text = getattr(args, "cutoff", None) or os.environ.get("REVIEW_CUTOFF", "").strip()
    if not text:
        return None
    cutoff = to_utc(text)
    if cutoff is None:
        die(f"not an ISO 8601 time: {text!r} (pass --cutoff or unset REVIEW_CUTOFF)")
    return cutoff.replace(microsecond=0)


def idle_deadline(args, now, cutoff=None):
    """The end of the timebox: the earliest of --until, --minutes, the ceiling and the cutoff.

    A check that ignored the cutoff took the whole remaining window (a 208-minute task
    in the run-898 fixture); the ceiling keeps every check short enough to yield to an MR.
    """
    cap = now + timedelta(minutes=IDLE_MAX_MINUTES)
    if cutoff is not None:
        cap = min(cap, cutoff)
    if args.until is not None:
        # Compare at the same precision as the deadline stored by iso().
        deadline = parse_iso(args.until).replace(microsecond=0)
        if deadline <= now:
            die("--until must still be in the future when the idle phase opens", 3)
        return min(deadline, cap)
    if args.minutes <= 0:
        die("--minutes must be a positive number of minutes")
    return min(now + timedelta(minutes=args.minutes), cap)


def check_idle_url(base):
    """Status and idle repeat this base URL in their dispatch instructions."""
    try:
        url = urllib.parse.urlsplit(base)
    except ValueError:
        die("invalid GitLab base URL")
    if url.username is not None or url.query or url.fragment:
        die("use a GitLab base URL without credentials, query or fragment for idle commands")


def idle_argv(args, cutoff):
    """Pin the checkout, ledger and queue even if the next process has different defaults."""
    argv = [str(Path(__file__).resolve()), "--state", str(Path(args.state).absolute()),
            "--url", args.url, "--project", args.project, "--target", args.target]
    if cutoff is not None:
        argv.extend(["--cutoff", iso(cutoff)])
    return [*argv, "idle"]


def close_argv(args, cutoff, entry, outcome="<outcome>"):
    argv = idle_argv(args, cutoff)
    if entry.get("id"):
        argv.extend(["--phase", str(entry["id"])])
    return [*argv, "--close", outcome]


def next_check_due(deadline, cutoff):
    due = deadline + timedelta(minutes=IDLE_CADENCE_MINUTES)
    return min(due, cutoff) if cutoff else due


def idle_wait_until(state, now, cutoff):
    """Use the last actual deadline in this run, even after early close or automatic expiry."""
    run = state.get("last_run", 0) + 1
    for entry in reversed(state.get("idle") or []):
        if not isinstance(entry, dict) or entry.get("run") != run:
            continue
        deadline = to_utc(entry.get("deadline"))
        if deadline is None:
            break
        due = next_check_due(deadline, cutoff)
        return due if now < due else None
    return None


def idle_offer(args, scope, now, cutoff):
    """The next action the common loop takes before it waits: one bounded quiet check."""
    question, start, evidence = IDLE_PROMPTS[scope]
    deadline = now + timedelta(minutes=IDLE_OFFER_MINUTES)
    if cutoff is not None:
        deadline = min(deadline, cutoff)
    # Round up a partial final minute; the explicit cutoff caps the actual opening.
    minutes = max(1, -int((now - deadline).total_seconds() // 60))
    argv = [*idle_argv(args, cutoff), "--minutes", str(minutes), "--scope", scope]
    return {
        "action": shlex.join(argv),
        "argv": argv,
        "scope": scope,
        "question": question,
        "start": start,
        "minutes": minutes,
        "deadline": iso(deadline),
        "cutoff": iso(cutoff) if cutoff else None,
        "evidence": evidence,
        "next_due": iso(next_check_due(deadline, cutoff)),
    }


def print_idle_offer(offer):
    print("next action:", offer["action"])
    print(f"question: {offer['question']}")
    print(f"start: {offer['start']}")
    print(f"bounds: read-only; stop at {offer['deadline']} or on a watcher alert or NEW/CHANGED MR")
    print(f"done: one finding at the target's head written where it belongs, or a quiet check naming "
          f"{offer['evidence']}; use the close command with --phase ID printed when it opens")
    print(f"next check due: {offer['next_due']} if opened now; check status after closing")


def idle_gate(api, args, state):
    """What stands between the run and an idle phase: the to-review list and the warnings.

    Both are computed from the complete inventory, so an MR on a later page counts
    (WI#1348) and a failed page dies before anything is decided.
    """
    commits = {name: api.branch_commit(name) for name in (args.target, "master")}
    rows, other = review_rows(api, state.get("mrs", {}), args.target, open_mrs_all(api))
    todo = [r["iid"] for r in rows if r["status"] != "UNCHANGED"]
    warnings = target_warnings(args.target, commits[args.target].get("committed_date"),
                               commits["master"].get("committed_date"), other)
    return todo, warnings


def to_utc(text):
    """An ISO 8601 time as an aware UTC datetime, or None when it is not one.

    A bare time is read as UTC. Values read from the ledger go through this, so a
    hand-edited state file cannot make a read-only command exit.
    """
    try:
        moment = datetime.fromisoformat(text.replace("Z", "+00:00"))
    except (AttributeError, ValueError, OverflowError):
        return None
    return moment.astimezone(timezone.utc) if moment.tzinfo else moment.replace(tzinfo=timezone.utc)


def parse_iso(text):
    """An ISO 8601 time as an aware UTC datetime; a bare time is read as UTC."""
    moment = to_utc(text)
    if moment is None:
        die(f"not an ISO 8601 time: {text!r}")
    return moment


def print_idle_task(entry, close):
    question, start, evidence = IDLE_PROMPTS[entry["scope"]]
    print(f"idle phase open: {entry['scope']}  run {entry['run']}  phase {entry['id']}  "
          f"{entry['start']} -> {entry['deadline']}")
    print(f"scope: {IDLE_SCOPES[entry['scope']]}")
    print(f"question: {question}")
    print(f"start: {start}")
    print("bounds: read-only; no MR head is checked out in the shared checkout, no cargo, no merge, "
          "no close, no tick. Stop at the deadline, and stop at once on a watcher alert or on a "
          "`status` that shows NEW or CHANGED: the review comes first.")
    print(f"done: one finding measured at the target's head and written where it belongs, or a quiet "
          f"check naming {evidence}")
    print("output: a comment on the existing work item, a new work item (4.6 filing rules), or the run "
          "report when the check is quiet. Replace <outcome> with evidence or 'quiet: what you checked'; "
          "keep --phase and append --item N for each item touched.")
    print("close:", shlex.join(close))
    print("on watcher alert:", shlex.join([*close[:-1], "interrupted: watcher alert on branch update"]))


def idle_inputs(state):
    """A note alone cannot invalidate the gate. A new phase also changes the rotation."""
    reviewed = {iid: mr["head_sha"] for iid, mr in state.get("mrs", {}).items()
                if isinstance(mr, dict) and mr.get("head_sha")}
    return state.get("last_run", 0), reviewed, state.get("idle", [])


def phase_ids(phases):
    """The ids already handed out, so a new phase never reuses one."""
    return {entry.get("id") for entry in phases if isinstance(entry, dict)}


def new_phase_id(phases, now):
    """An id unique in the ledger: two phases can start in the same second (run 898)."""
    base = "idle-" + now.strftime("%Y%m%dT%H%M%SZ")
    if base not in phase_ids(phases):
        return base
    serial = 2
    while f"{base}-{serial}" in phase_ids(phases):
        serial += 1
    return f"{base}-{serial}"


def expire_stale(phases, now):
    """Record what happened to phases nobody closed: the deadline is enforced, not advisory."""
    for entry in phases:
        if isinstance(entry, dict) and not entry.get("closed_at") and phase_expired(entry, now):
            entry["closed_at"] = entry["deadline"]
            entry["outcome"] = "expired: the deadline passed without a close"
            entry["expired"] = True


def open_phase(args, snapshot):
    with edit_state(args.state) as state:
        if idle_inputs(state) != idle_inputs(snapshot):
            die("run, reviewed heads or idle phase changed during inventory; run `status` again", 3)
        phases = state.setdefault("idle", [])
        if not isinstance(phases, list):
            die("the state file's `idle` is not a list; fix it by hand (7.1)")
        now = datetime.now(timezone.utc)
        cutoff = idle_cutoff(args)
        if cutoff is not None and cutoff <= now:
            die("the active cutoff has passed: the run is over; nothing to open (4.5)", 3)
        wait = idle_wait_until(state, now, cutoff)
        if wait is not None:
            die(f"next quiet check is not due: wait until {iso(wait)} or a watcher alert, then run status", 3)
        expire_stale(phases, now)
        scope = args.scope or next_scope(phases)
        entry = {"id": new_phase_id(phases, now), "run": state.get("last_run", 0) + 1, "scope": scope,
                 "start": iso(now), "deadline": iso(idle_deadline(args, now, cutoff))}
        if cutoff is not None:
            entry["cutoff"] = iso(cutoff)
        close = close_argv(args, cutoff, entry)
        phases.append(entry)
    print_idle_task(entry, close)


def close_outcome(args):
    """What the phase produced. An outcome has to be evidenced, or the close is refused."""
    outcome = args.close.strip()
    if not outcome:
        die("--close needs what happened; a quiet check is an outcome")
    prefix = OUTCOME_PREFIX.match(outcome)
    if prefix and any(char.isalpha() for char in outcome[prefix.end():]):
        return outcome
    if EVIDENCE.search(outcome) or (args.item and not prefix):
        return outcome
    die("the outcome names no source: give a file:line, #work item, pipeline N, URL, --item N, "
        "'quiet: what you checked', 'interrupted: reason' or 'expired: reason'", 3)


def close_target(state, args):
    """The phase this close belongs to, decided under the writer lock.

    A late result of an older phase must not close a newer one (run 898: a `tooling`
    close delivered after `docs` opened was assigned to `docs`). Only a single
    open phase created before IDs were introduced can be closed without --phase.
    """
    phases = [entry for entry in state.get("idle") or [] if isinstance(entry, dict)]
    wanted = getattr(args, "phase", None)
    if wanted is None:
        live = [entry for entry in phases if not entry.get("closed_at")]
        if len(live) > 1:
            die("more than one idle phase is open: name the one to close with --phase", 3)
        if not live:
            die("no idle phase is open: nothing to close", 3)
        if live[0].get("id"):
            die("closing this phase requires --phase ID from the original dispatch", 3)
        return live[0]
    for entry in phases:
        if entry.get("id") != wanted:
            continue
        if not entry.get("closed_at") or entry.get("expired"):
            return entry
        die(f"phase {wanted} was closed at {entry['closed_at']}: a late result never replaces it", 3)
    die(f"no idle phase has the id {wanted}: nothing to close", 3)


def close_phase(args):
    with edit_state(args.state) as state:
        entry = close_target(state, args)
        outcome = close_outcome(args)
        closed = datetime.now(timezone.utc)
        entry["closed_at"] = iso(closed)
        entry["outcome"] = outcome
        entry.pop("expired", None)
        if args.item:
            entry["items"] = list(args.item)
        deadline = to_utc(entry.get("deadline"))
        late = int((closed - deadline).total_seconds() // 60) if deadline else 0
        if late > 0:
            entry["late_minutes"] = late
    print(f"idle phase closed: {entry['scope']} phase {entry.get('id', '-')} "
          f"{entry['start']} -> {entry['closed_at']}"
          + (f" ({late} min past the deadline)" if late > 0 else "")
          + (f"  items: {entry['items']}" if args.item else "")
          + f"\noutcome: {entry['outcome']}")


def cmd_idle(args):
    if args.close is not None:
        close_phase(args)
        return
    if args.phase is not None or args.item:
        die("--phase and --item require --close")
    check_idle_url(args.url)
    state = load_state(args.state)
    current = open_idle(state)
    if current and not phase_expired(current, datetime.now(timezone.utc)):
        close = close_argv(args, idle_cutoff(args), current)
        die(f"an idle phase is already open ({current['scope']}, phase {current.get('id', '-')}, "
            f"started {current.get('start')}, deadline {current.get('deadline')}): close it first\n"
            f"close: {shlex.join(close)}", 3)
    todo, warnings = idle_gate(Api(args.url, args.project), args, state)
    if todo:
        die("the queue is not empty: " + ", ".join(f"!{iid}" for iid in todo)
            + " is NEW or CHANGED; review it first (4.2)", 3)
    if warnings:
        die("the inventory is not trustworthy: " + " | ".join(warnings)
            + "; return control to the reviewer (4.1)", 3)
    open_phase(args, state)


def cmd_jobs(args):
    api = Api(args.url, args.project)
    pipe = api.get(f"/pipelines/{args.pipeline}")
    jobs = api.get(f"/pipelines/{args.pipeline}/jobs", per_page=100)
    counts = Counter(j["status"] for j in jobs)
    print(f"pipeline {pipe['id']} {pipe['status']} sha {short(pipe['sha'])} ref {pipe['ref']} "
          f"created {pipe['created_at']} finished {pipe.get('finished_at')}")
    print("jobs: " + ", ".join(f"{k}={v}" for k, v in sorted(counts.items())) + f" (total {len(jobs)})")
    for job in jobs:
        if job["status"] != "success":
            print(f"  {job['id']}  {job['status']:<10} {job['name']}")


def cmd_post(args):
    body = Path(args.file).read_text()
    if not body.strip():
        die(f"{args.file} is empty")
    if not args.head and not args.any_head:
        die("pass --head SHA (the head you reviewed) or --any-head to skip the check")
    if args.record and not args.dry_run:
        load_state(args.state)  # fail before posting, not after: a posted note cannot be taken back
    api = Api(args.url, args.project)
    mr = api.get(f"/merge_requests/{args.iid}")
    if mr["state"] != "opened":
        die(f"refused: !{args.iid} is {mr['state']}", 3)
    if args.head and not mr["sha"].startswith(args.head):
        die(f"refused: !{args.iid} head is {short(mr['sha'])}, you reviewed {short(args.head)}; "
            "review the new head before posting", 3)
    print(f"!{args.iid} head {short(mr['sha'])} ({mr['detailed_merge_status']}), "
          f"{len(body)} chars from {args.file}, first line: {body.splitlines()[0][:80]}")
    if args.dry_run:
        print("dry run: nothing posted")
        return
    disc = api.post(f"/merge_requests/{args.iid}/discussions", body=body)
    note = disc["notes"][0]
    print(f"posted note {note['id']} at {note['created_at']}")
    if args.record:
        reviewed = mr["sha"] if args.head else None
        record_note(args.state, args.iid, int(note["id"]), note["created_at"], reviewed)


def cmd_note_id(args):
    record_note(args.state, args.iid, args.note_id, args.at or now_iso(), args.head)


def merge_fragment(state, frag, force):
    run = frag.get("last_run")
    if run is None:
        die("fragment has no last_run")
    if not force and state.get("last_run") != run - 1:
        die(f"state last_run is {state.get('last_run')}, fragment is for run {run}; "
            "already merged, or a run is missing (use --force to merge anyway)", 3)
    entry = frag.get("runs_entry")
    if entry is not None:
        if entry.get("run") != run:
            die(f"runs_entry.run {entry.get('run')} != last_run {run}")
        if any(r.get("run") == run for r in state.get("runs", [])):
            die(f"state already has a runs entry for run {run}", 3)

    changes = []
    for iid, new in (frag.get("mrs") or {}).items():
        cur = state.setdefault("mrs", {}).get(str(iid)) or {}
        for key, val in new.items():
            if key.startswith("_"):
                continue
            if key == "posted_note_ids":
                merged = list(cur.get(key) or [])
                merged += [v for v in (val or []) if v not in merged]
                cur[key] = merged
            else:
                cur[key] = val
        state["mrs"][str(iid)] = cur
        changes.append(f"mrs[{iid}] <- {sorted(k for k in new if not k.startswith('_'))}")
    if entry is not None:
        state.setdefault("runs", []).append(entry)
        changes.append(f"runs += run {run}")
    for key in ("last_run", "last_run_at", "report", "next_prefix"):
        if key in frag:
            state[key] = frag[key]
            changes.append(f"{key} = {frag[key]}")
    if frag.get("target_head"):
        state.setdefault("target_heads", {})[f"run{run}"] = frag["target_head"]
        changes.append(f"target_heads[run{run}] = {frag['target_head']}")
    if frag.get("report") and frag["report"] not in state.setdefault("previous_reports", []):
        state["previous_reports"].append(frag["report"])
    return changes


def cmd_merge_state(args):
    try:
        frag = json.loads(Path(args.fragment).read_text())
    except (OSError, json.JSONDecodeError) as exc:
        die(f"cannot read fragment: {exc}")
    with edit_state(args.state, dry_run=args.dry_run) as state:
        changes = merge_fragment(state, frag, args.force)
    for line in changes:
        print(("would apply: " if args.dry_run else "applied: ") + line)
    if not args.dry_run:
        print(f"state written: last_run={state['last_run']} next_prefix={state.get('next_prefix')}")


def cmd_prefix(args):
    state = load_state(args.state)
    cur = state.get("next_prefix")
    out = []
    for _ in range(args.count):
        out.append(cur)
        cur = next_prefix(cur)
    print(" ".join(out))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--state", default=str(STATE_DEFAULT), help=f"state file (default {STATE_DEFAULT})")
    parser.add_argument("--url", default=URL_DEFAULT, help="GitLab base URL ($GITLAB_URL)")
    parser.add_argument("--project", default=PROJECT_DEFAULT, help="project path ($GITLAB_PROJECT)")
    parser.add_argument("--target", default=TARGET_DEFAULT, help="review target branch ($REVIEW_TARGET)")
    parser.add_argument("--cutoff", help="the run's active cutoff, ISO 8601 ($REVIEW_CUTOFF): "
                                         "no idle phase or next check is offered past it")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p = sub.add_parser("init", help="create an empty state file; refuses when one exists")
    p.set_defaults(func=cmd_init)

    p = sub.add_parser("status", help="open MRs against the target vs the state file")
    p.add_argument("--json", action="store_true")
    p.set_defaults(func=cmd_status)

    p = sub.add_parser("jobs", help="job summary of one pipeline")
    p.add_argument("pipeline")
    p.set_defaults(func=cmd_jobs)

    p = sub.add_parser("post", help="post a staged note file as a new MR discussion")
    p.add_argument("iid")
    p.add_argument("file")
    p.add_argument("--head", help="head sha (prefix ok) the note was written for; refused if the MR moved")
    p.add_argument("--any-head", action="store_true", help="skip the head check")
    p.add_argument("--record", action="store_true",
                   help="record the note id in the state file (with --head, also the reviewed head)")
    p.add_argument("--dry-run", action="store_true")
    p.set_defaults(func=cmd_post)

    p = sub.add_parser("note-id", help="record an already-posted note id")
    p.add_argument("iid")
    p.add_argument("note_id", type=int)
    p.add_argument("--at", help="created_at (default now)")
    p.add_argument("--head", help="the head that was reviewed (overwrites any recorded head)")
    p.set_defaults(func=cmd_note_id)

    p = sub.add_parser("merge-state", help="merge a run fragment into the state file")
    p.add_argument("fragment")
    p.add_argument("--dry-run", action="store_true")
    p.add_argument("--force", action="store_true", help="skip the last_run+1 check")
    p.set_defaults(func=cmd_merge_state)

    p = sub.add_parser("prefix", help="print the next N prefixes")
    p.add_argument("count", nargs="?", type=int, default=1)
    p.set_defaults(func=cmd_prefix)

    p = sub.add_parser("idle", help="bounded idle-time prodding phase when the queue is empty (runbook 4.7)")
    p.add_argument("--minutes", type=int, default=15, help="timebox in minutes (default 15)")
    p.add_argument("--until", help="future ISO 8601 deadline (default zone UTC); overrides --minutes")
    p.add_argument("--scope", choices=sorted(IDLE_SCOPES), help="what to prod (default: the rotation)")
    p.add_argument("--close", metavar="OUTCOME", help="record evidence, quiet: description, "
                   "interrupted: reason or expired: reason; requires --phase ID")
    p.add_argument("--phase", metavar="ID", help="required with --close except for a single legacy ID-less phase")
    p.add_argument("--item", type=int, action="append", help="work item the phase touched (repeatable, with --close)")
    p.set_defaults(func=cmd_idle)

    args = parser.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
