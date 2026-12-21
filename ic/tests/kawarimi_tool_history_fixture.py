"""WI#1263: import synthetic Hermes state into the PostgreSQL history test."""

import json
import os
import sqlite3
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from hermes_kawarimi.extract import extract
from hermes_kawarimi.loader import _populate
from hermes_kawarimi.mapper import map_agent


def standard_rows():
    fixture = Path(__file__).parent / "fixtures/kawarimi_tool_history.json"
    rows = json.loads(fixture.read_text())["source"]
    rows.extend([
        {"id": 8, "role": "user", "content": "plain"},
        {"id": 9, "role": "assistant", "content": "hello"},
        {"id": 10, "role": "user", "content": "call only"},
        {"id": 11, "role": "assistant", "tool_calls": [{"name": "memory"}]},
        {"id": 12, "role": "tool", "content": "remembered"},
        {"id": 13, "role": "assistant", "content": "recorded"},
        {"id": 14, "role": "user", "content": "mixed"},
        {"id": 15, "role": "assistant", "content": "Checking.", "tool_calls": [{"name": "read"}]},
        {"id": 16, "role": "tool", "content": "found", "tool_name": "read"},
        {"id": 17, "role": "assistant", "content": "checked"},
        {"id": 18, "role": "user", "content": "malformed"},
        {"id": 19, "role": "assistant", "tool_calls": "malformed-private-call"},
        {"id": 20, "role": "tool", "content": "recoverable"},
        {"id": 21, "role": "assistant", "content": "final"},
    ])
    return rows


def repair_rows(corrected: bool, result: str = ""):
    rows = [
        {"id": 1, "timestamp": 1, "role": "user", "content": "question"},
        {"id": 2, "timestamp": 1, "role": "assistant",
         "tool_calls": [{"name": "memory"}] if corrected else "malformed-private-call"},
        {"id": 3, "timestamp": 1, "role": "tool", "content": "remembered"},
        {"id": 4, "timestamp": 1, "role": "assistant", "content": "answer"},
        {"id": 5, "role": "user", "content": "another question"},
        {"id": 6, "role": "assistant", "content": "going to check", "tool_calls": "malformed-private-call"},
        {"id": 7, "role": "tool", "content": "unassociated-private-result"},
        {"id": 8, "role": "assistant", "content": "final"},
    ]
    if not result:
        return rows
    # Only the first exchange, with no result slot freed by the repair.
    rows = rows[:4]
    if result == "absent":
        del rows[2]
    elif result == "blank":
        rows[2]["content"] = " "
    elif result == "unmatched":
        rows[2]["tool_call_id"] = "unrelated"
    else:
        raise ValueError("unknown result fixture")
    return rows


def snapshot(home: Path, session: str, rows):
    db = sqlite3.connect(home / "state.db")
    try:
        db.execute("CREATE TABLE sessions (id TEXT, source TEXT, started_at REAL)")
        db.execute("INSERT INTO sessions VALUES (?, 'gateway', 1)", (session,))
        db.execute("CREATE TABLE messages (session_id TEXT, id INTEGER, timestamp REAL, "
                   "role TEXT, content TEXT, tool_calls TEXT, tool_name TEXT, tool_call_id TEXT)")
        for row in rows:
            calls = row.get("tool_calls")
            db.execute("INSERT INTO messages VALUES (?,?,?,?,?,?,?,?)", (
                session, row["id"], row.get("timestamp", row["id"]), row["role"], row.get("content"),
                json.dumps(calls) if isinstance(calls, list) else calls,
                row.get("tool_name"), row.get("tool_call_id"),
            ))
        db.commit()
    finally:
        db.close()
    return extract(str(home))


def main():
    url = os.environ["DATABASE_URL"]
    mode, _, result = sys.argv[2].partition(":")
    if mode in ("malformed", "corrected"):
        rows = repair_rows(mode == "corrected", result)
    else:
        rows = standard_rows()
    with tempfile.TemporaryDirectory() as home:
        source = snapshot(Path(home), sys.argv[1], rows)
    mapped = map_agent(source)
    if mode == "reimport":
        # The release wrote one message per source id, coalescing text or JSON.
        for msg in source.sessions[0].messages:
            msg.content = msg.content or msg.tool_calls
            msg.tool_calls = None
        legacy = map_agent(source)
        assert len(legacy.conversations[0].messages) == 21
        _populate(url, "test-user", legacy)
    _populate(url, "test-user", mapped)
    print(mapped.conversations[0].id)


if __name__ == "__main__":
    main()
