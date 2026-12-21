"""Unit tests for the imported tool-call transcript fold (WI#1263).

Covers the four shapes the work item names — a plain conversation, a call-only
assistant row, a mixed text/call row and two successive calls — plus the
unsupported shapes that must be reported without leaking arguments or results.
"""

from __future__ import annotations

import json
import unittest

from hermes_kawarimi.model import HermesMessage, HermesSession
from hermes_kawarimi.tool_transcript import (
    PREVIEW_BYTES,
    fold_session_messages,
    generate_tool_call_id,
    parse_calls,
    truncate_middle,
    truncate_preview,
)
from hermes_kawarimi.mapper import map_agent
from hermes_kawarimi.model import HermesAgentSnapshot


def _call(call_id: str, name: str, arguments: str = "{}") -> dict:
    return {"id": call_id, "type": "function", "function": {"name": name, "arguments": arguments}}


def _session(messages: list[HermesMessage]) -> HermesSession:
    session = HermesSession(id="sess-1", source="cli", started_at=1700000000.0)
    session.messages = messages
    return session


def _fold(messages: list[HermesMessage]):
    return fold_session_messages(messages, "sess-1")


class PlainConversationTest(unittest.TestCase):
    def test_rows_pass_through_untouched(self) -> None:
        rows, retired, warnings = _fold(
            [
                HermesMessage(id=1, role="user", content="hello", timestamp=1.0),
                HermesMessage(id=2, role="assistant", content="hi", timestamp=2.0),
            ]
        )
        self.assertEqual([(r.role, r.content) for r in rows], [("user", "hello"), ("assistant", "hi")])
        self.assertEqual(retired, [])
        self.assertEqual(warnings, [])

    def test_role_is_lowercased(self) -> None:
        rows, _, _ = _fold([HermesMessage(id=1, role="USER", content="x", timestamp=1.0)])
        self.assertEqual(rows[0].role, "user")

    def test_null_content_stays_a_string(self) -> None:
        rows, _, _ = _fold([HermesMessage(id=1, role="assistant", content=None, timestamp=1.0)])
        self.assertEqual(rows[0].content, "")


class CallOnlyRowTest(unittest.TestCase):
    def _rows(self):
        return _fold(
            [
                HermesMessage(id=1, role="user", content="remember this", timestamp=1.0),
                HermesMessage(
                    id=2,
                    role="assistant",
                    content=None,
                    timestamp=2.0,
                    tool_calls=json.dumps([_call("call_1", "memory", '{"secret":"value"}')]),
                ),
                HermesMessage(id=3, role="tool", content="stored", timestamp=3.0, tool_name="memory"),
                HermesMessage(id=4, role="assistant", content="Done.", timestamp=4.0),
            ]
        )

    def test_call_becomes_a_native_tool_calls_row(self) -> None:
        rows, _, _ = self._rows()
        self.assertEqual([r.role for r in rows], ["user", "tool_calls", "assistant"])
        payload = json.loads(rows[1].content)
        # A bare array — the shape LunarWing's own writer persists.
        self.assertIsInstance(payload, list)
        self.assertEqual(payload[0]["name"], "memory")
        self.assertTrue(payload[0]["call_id"])

    def test_result_is_associated_with_its_call(self) -> None:
        rows, _, _ = self._rows()
        payload = json.loads(rows[1].content)
        self.assertEqual(payload[0]["result_preview"], "stored")
        self.assertEqual(payload[0]["result"], "stored")

    def test_final_answer_is_retained(self) -> None:
        rows, _, _ = self._rows()
        self.assertEqual(rows[2].content, "Done.")

    def test_tool_row_is_retired_not_written(self) -> None:
        _, retired, _ = self._rows()
        self.assertEqual(retired, [3])

    def test_arguments_are_never_persisted(self) -> None:
        rows, _, _ = self._rows()
        self.assertNotIn("secret", rows[1].content)
        self.assertNotIn("arguments", rows[1].content)

    def test_no_warnings_for_a_supported_shape(self) -> None:
        _, _, warnings = self._rows()
        self.assertEqual(warnings, [])


class MixedTextAndCallRowTest(unittest.TestCase):
    def _rows(self):
        return _fold(
            [
                HermesMessage(
                    id=1,
                    role="assistant",
                    content="I will check.",
                    timestamp=1.0,
                    tool_calls=json.dumps([_call("call_1", "search")]),
                ),
                HermesMessage(id=2, role="tool", content="found", timestamp=2.0, tool_name="search"),
            ]
        )

    def test_prose_survives_next_to_the_call(self) -> None:
        rows, _, _ = self._rows()
        payload = json.loads(rows[0].content)
        self.assertEqual(payload["assistant_text"], "I will check.")
        self.assertEqual(payload["calls"][0]["name"], "search")

    def test_prose_is_not_a_second_assistant_answer(self) -> None:
        rows, _, _ = self._rows()
        self.assertEqual([r.role for r in rows], ["tool_calls"])

    def test_result_still_attaches(self) -> None:
        rows, _, _ = self._rows()
        self.assertEqual(json.loads(rows[0].content)["calls"][0]["result"], "found")


class SuccessiveCallsTest(unittest.TestCase):
    def _rows(self):
        return _fold(
            [
                HermesMessage(id=1, role="user", content="q", timestamp=1.0),
                HermesMessage(
                    id=2,
                    role="assistant",
                    content=None,
                    timestamp=2.0,
                    tool_calls=json.dumps([_call("c1", "memory"), _call("c2", "search")]),
                ),
                HermesMessage(id=3, role="tool", content="r1", timestamp=3.0, tool_name="memory"),
                HermesMessage(id=4, role="tool", content="r2", timestamp=4.0, tool_name="search"),
                HermesMessage(
                    id=5,
                    role="assistant",
                    content=None,
                    timestamp=5.0,
                    tool_calls=json.dumps([_call("c3", "write")]),
                ),
                HermesMessage(id=6, role="tool", content="r3", timestamp=6.0, tool_name="write"),
                HermesMessage(id=7, role="assistant", content="Final.", timestamp=7.0),
            ]
        )

    def test_each_call_row_keeps_its_own_sequence(self) -> None:
        rows, _, _ = self._rows()
        self.assertEqual(
            [r.role for r in rows], ["user", "tool_calls", "tool_calls", "assistant"]
        )
        first = json.loads(rows[1].content)
        second = json.loads(rows[2].content)
        self.assertEqual([c["name"] for c in first], ["memory", "search"])
        self.assertEqual([c["name"] for c in second], ["write"])

    def test_results_stay_with_their_own_row(self) -> None:
        rows, _, _ = self._rows()
        first = json.loads(rows[1].content)
        second = json.loads(rows[2].content)
        self.assertEqual([c["result"] for c in first], ["r1", "r2"])
        self.assertEqual([c["result"] for c in second], ["r3"])

    def test_call_ids_are_distinct(self) -> None:
        rows, _, _ = self._rows()
        ids = [c["call_id"] for r in rows if r.role == "tool_calls" for c in json.loads(r.content)]
        self.assertEqual(len(ids), len(set(ids)))

    def test_every_tool_row_is_retired(self) -> None:
        _, retired, _ = self._rows()
        self.assertEqual(retired, [3, 4, 6])


class ResultMatchingTest(unittest.TestCase):
    def test_call_id_wins_over_position(self) -> None:
        rows, _, warnings = _fold(
            [
                HermesMessage(
                    id=1,
                    role="assistant",
                    content=None,
                    timestamp=1.0,
                    tool_calls=json.dumps([_call("c1", "memory"), _call("c2", "search")]),
                ),
                HermesMessage(id=2, role="tool", content="second", timestamp=2.0, tool_call_id="c2"),
                HermesMessage(id=3, role="tool", content="first", timestamp=3.0, tool_call_id="c1"),
            ]
        )
        calls = json.loads(rows[0].content)
        self.assertEqual(calls[0]["result"], "first")
        self.assertEqual(calls[1]["result"], "second")
        self.assertEqual(warnings, [])

    def test_unmatched_result_is_reported_and_retired(self) -> None:
        rows, retired, warnings = _fold(
            [HermesMessage(id=1, role="tool", content="orphan", timestamp=1.0)]
        )
        self.assertEqual(rows, [])
        self.assertEqual(retired, [1])
        self.assertEqual(len(warnings), 1)
        self.assertIn("no matching call", warnings[0])

    def test_empty_result_is_reported_without_the_value(self) -> None:
        rows, _, warnings = _fold(
            [
                HermesMessage(
                    id=1,
                    role="assistant",
                    content=None,
                    timestamp=1.0,
                    tool_calls=json.dumps([_call("c1", "memory")]),
                ),
                HermesMessage(id=2, role="tool", content=None, timestamp=2.0, tool_name="memory"),
            ]
        )
        calls = json.loads(rows[0].content)
        self.assertNotIn("result", calls[0])
        self.assertEqual(len(warnings), 1)


class UnsupportedShapeTest(unittest.TestCase):
    def test_invalid_json_keeps_prose_and_reports(self) -> None:
        rows, _, warnings = _fold(
            [
                HermesMessage(
                    id=1,
                    role="assistant",
                    content="prose",
                    timestamp=1.0,
                    tool_calls="not json",
                )
            ]
        )
        self.assertEqual([(r.role, r.content) for r in rows], [("assistant", "prose")])
        self.assertEqual(len(warnings), 1)

    def test_non_array_payload_is_reported(self) -> None:
        _, _, warnings = _fold(
            [HermesMessage(id=1, role="assistant", content=None, timestamp=1.0, tool_calls='{"t":1}')]
        )
        self.assertIn("not a JSON array", warnings[0])

    def test_unusable_call_entry_is_counted_not_named(self) -> None:
        rows, _, warnings = _fold(
            [
                HermesMessage(
                    id=1,
                    role="assistant",
                    content=None,
                    timestamp=1.0,
                    tool_calls=json.dumps([{"function": {}}, {"name": "ok"}]),
                )
            ]
        )
        payload = json.loads(rows[0].content)
        self.assertEqual([c["name"] for c in payload], ["ok"])
        self.assertIn("1 call entries", warnings[0])

    def test_empty_call_list_keeps_prose(self) -> None:
        rows, _, _ = _fold(
            [HermesMessage(id=1, role="assistant", content="prose", timestamp=1.0, tool_calls="[]")]
        )
        self.assertEqual([(r.role, r.content) for r in rows], [("assistant", "prose")])

    def test_warnings_never_carry_arguments_or_results(self) -> None:
        _, _, warnings = _fold(
            [
                HermesMessage(
                    id=1,
                    role="assistant",
                    content=None,
                    timestamp=1.0,
                    tool_calls=json.dumps([_call("c1", "memory", '{"token":"sk-private"}')]),
                ),
                HermesMessage(id=2, role="tool", content="private-result", timestamp=2.0),
                HermesMessage(id=3, role="tool", content="private-orphan", timestamp=3.0),
            ]
        )
        blob = " ".join(warnings)
        self.assertNotIn("sk-private", blob)
        self.assertNotIn("private-result", blob)
        self.assertNotIn("private-orphan", blob)


class TruncationTest(unittest.TestCase):
    def test_preview_is_byte_budgeted(self) -> None:
        self.assertEqual(truncate_preview("x" * 10, 500), "x" * 10)
        self.assertLessEqual(len(truncate_preview("x" * 5000, 500).encode()), PREVIEW_BYTES + 3)

    def test_preview_respects_char_boundaries(self) -> None:
        out = truncate_preview("é" * 1000, 501)
        self.assertTrue(out.encode().decode("utf-8"))

    def test_preview_recloses_tool_output(self) -> None:
        body = "<tool_output>" + "y" * 1000
        self.assertTrue(truncate_preview(body, 200).endswith("</tool_output>"))

    def test_middle_keeps_both_ends(self) -> None:
        out = truncate_middle("a" * 400 + "TAIL", 200)
        self.assertTrue(out.startswith("aaa"))
        self.assertTrue(out.endswith("TAIL"))
        self.assertLessEqual(len(out.encode()), 200)

    def test_middle_passes_short_input_through(self) -> None:
        self.assertEqual(truncate_middle("short", 200), "short")


class CallIdTest(unittest.TestCase):
    def test_id_is_nine_base62_chars(self) -> None:
        for seed in range(0, 200):
            call_id = generate_tool_call_id(seed, seed + 1)
            self.assertEqual(len(call_id), 9)
            self.assertTrue(call_id.isalnum())

    def test_ids_are_deterministic(self) -> None:
        self.assertEqual(generate_tool_call_id(7, 2), generate_tool_call_id(7, 2))


class ParseCallsTest(unittest.TestCase):
    def test_openai_shape_and_bare_shape(self) -> None:
        usable, skipped = parse_calls(json.dumps([_call("c", "memory"), {"name": "search"}]))
        self.assertEqual([_call_name_of(e) for e in usable], ["memory", "search"])
        self.assertEqual(skipped, 0)

    def test_non_object_entries_are_counted(self) -> None:
        usable, skipped = parse_calls(json.dumps(["nope", 3, {"name": "ok"}]))
        self.assertEqual(len(usable), 1)
        self.assertEqual(skipped, 2)


def _call_name_of(entry: dict) -> str:
    function = entry.get("function")
    if isinstance(function, dict) and function.get("name"):
        return function["name"]
    return entry["name"]


class MapperIntegrationTest(unittest.TestCase):
    def test_mapped_rows_carry_the_fold(self) -> None:
        snap = HermesAgentSnapshot(source_path="/x")
        snap.sessions = [
            _session(
                [
                    HermesMessage(id=1, role="user", content="q", timestamp=1.0),
                    HermesMessage(
                        id=2,
                        role="assistant",
                        content="checking",
                        timestamp=2.0,
                        tool_calls=json.dumps([_call("c1", "memory")]),
                    ),
                    HermesMessage(id=3, role="tool", content="r", timestamp=3.0, tool_name="memory"),
                    HermesMessage(id=4, role="assistant", content="done", timestamp=4.0),
                ]
            )
        ]
        mapped = map_agent(snap)
        conv = mapped.conversations[0]
        self.assertEqual([m.role for m in conv.messages], ["user", "tool_calls", "assistant"])
        self.assertEqual(conv.retired_message_ids, [3])
        # Ids stay derived from the source message id, so a re-import updates.
        self.assertEqual(len({m.id for m in conv.messages}), 3)


if __name__ == "__main__":
    unittest.main()
