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


def snapshot(home: Path, session: str):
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
    db = sqlite3.connect(home / "state.db")
    try:
        db.execute("CREATE TABLE sessions (id TEXT, source TEXT, started_at REAL)")
        db.execute("INSERT INTO sessions VALUES (?, 'gateway', 1)", (session,))
        db.execute("CREATE TABLE messages (session_id TEXT, id INTEGER, timestamp REAL, "
                   "role TEXT, content TEXT, tool_calls TEXT, tool_name TEXT, tool_call_id TEXT)")
        for row in rows:
            calls = row.get("tool_calls")
            db.execute("INSERT INTO messages VALUES (?,?,?,?,?,?,?,?)", (
                session, row["id"], row["id"], row["role"], row.get("content"),
                json.dumps(calls) if isinstance(calls, list) else calls,
                row.get("tool_name"), row.get("tool_call_id"),
            ))
        db.commit()
    finally:
        db.close()
    return extract(str(home))


def main():
    url = os.environ["DATABASE_URL"]
    with tempfile.TemporaryDirectory() as home:
        source = snapshot(Path(home), sys.argv[1])
    mapped = map_agent(source)
    if sys.argv[2] == "reimport":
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
