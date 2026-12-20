"""Run the production importer against the Rust test's disposable PostgreSQL DB."""

import json
import os
import sys
from pathlib import Path
from unittest.mock import patch

import psycopg2
from psycopg2.extensions import cursor

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from hermes_kawarimi.loader import _populate
from hermes_kawarimi.model import MappedAgent, MappedMemoryDoc


class FailAfterDelete(cursor):
    def execute(self, sql, params=None):
        super().execute(sql, params)
        if sql.startswith("DELETE FROM memory_chunks") and self.rowcount > 0:
            raise RuntimeError("injected after deleting real chunks")


def main():
    request = json.load(sys.stdin)
    mapped = MappedAgent(memory_docs=[
        MappedMemoryDoc(path=path, content=body, metadata={"imported_from": "hermes"})
        for path, body in request["documents"]
    ])
    url = os.environ["DATABASE_URL"]
    owner = request["owner"]
    if request["rollback"]:
        conn = psycopg2.connect(url, cursor_factory=FailAfterDelete)
        with patch.object(psycopg2, "connect", return_value=conn):
            try:
                _populate(url, owner, mapped)
            except RuntimeError as exc:
                if str(exc) == "injected after deleting real chunks":
                    return
                raise
        raise AssertionError("rollback fixture never deleted a chunk")
    counts = _populate(url, owner, mapped)
    assert counts["memory_docs"] == len(mapped.memory_docs)


if __name__ == "__main__":
    main()
