"""Tests for the ported chunker, the provider settings, and the HTTP calls.

The chunker must agree with ``ic/src/workspace/chunker.rs`` exactly: a
divergence would give imported documents a projection the runtime would not
have built, and the runtime's own repair sweep would then re-chunk them.
``chunk_document`` is therefore checked against a transcription of the Rust
loop rather than against hand-written expectations.
"""

from __future__ import annotations

import json
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from typing import ClassVar
from unittest import mock

from hermes_kawarimi.embeddings import (
    CHUNK_SIZE,
    MIN_CHUNK_SIZE,
    EmbeddingError,
    EmbeddingSettings,
    chunk_document,
    embed_batch,
    is_search_indexable_path,
    settings_from_env,
)


def rust_chunk_document(content: str) -> list[str]:
    """``ic/src/workspace/chunker.rs::chunk_document``, transcribed."""
    if not content:
        return []
    words = content.split()
    if not words:
        return []
    if len(words) <= CHUNK_SIZE:
        return [content]
    step = max(CHUNK_SIZE - int(CHUNK_SIZE * 0.15), 1)
    chunks: list[str] = []
    start = 0
    while start < len(words):
        end = min(start + CHUNK_SIZE, len(words))
        chunk_words = words[start:end]
        if len(chunk_words) < MIN_CHUNK_SIZE and chunks:
            chunks[-1] = chunks[-1] + " " + " ".join(chunk_words)
            break
        chunks.append(" ".join(chunk_words))
        start += step
        if start + MIN_CHUNK_SIZE >= len(words) and end == len(words):
            break
    return chunks


class ChunkerParityTest(unittest.TestCase):
    def test_matches_the_rust_loop_across_word_counts(self) -> None:
        for count in (1, 2, 49, 50, 51, 799, 800, 801, 850, 1200, 1600, 2000, 5000):
            text = " ".join(f"w{i}" for i in range(count))
            self.assertEqual(
                rust_chunk_document(text),
                chunk_document(text),
                f"{count} words",
            )

    def test_empty_and_whitespace_only_produce_no_chunks(self) -> None:
        self.assertEqual(chunk_document(""), [])
        self.assertEqual(chunk_document("   \n\t "), [])

    def test_short_content_is_one_verbatim_chunk(self) -> None:
        text = "one two\nthree  four"
        self.assertEqual(chunk_document(text), [text])

    def test_a_tiny_trailing_chunk_merges_into_the_previous_one(self) -> None:
        words = CHUNK_SIZE + 10
        text = " ".join(f"w{i}" for i in range(words))
        chunks = chunk_document(text)
        self.assertLessEqual(len(chunks), 2)
        self.assertGreater(len(chunks[-1].split()), MIN_CHUNK_SIZE)


class IndexablePathTest(unittest.TestCase):
    def test_ordinary_paths_are_indexable(self) -> None:
        for path in ("SOUL.md", "memories/notes.md", "imported/hermes-memory/mem0/1"):
            self.assertTrue(is_search_indexable_path(path), path)

    def test_engine_runtime_is_not_indexable(self) -> None:
        self.assertFalse(is_search_indexable_path("engine/.runtime"))
        self.assertFalse(is_search_indexable_path("engine/.runtime/state.json"))

    def test_mission_family_is_not_indexable(self) -> None:
        self.assertFalse(is_search_indexable_path("engine/projects/p/missions/m.json"))
        self.assertFalse(is_search_indexable_path("engine/projects/p/missions.json"))
        self.assertFalse(
            is_search_indexable_path("engine/projects/p/missions.json.bak")
        )

    def test_non_mission_project_paths_stay_indexable(self) -> None:
        self.assertTrue(is_search_indexable_path("engine/projects/p/project.json"))


class SettingsTest(unittest.TestCase):
    def test_disabled_by_default(self) -> None:
        settings = settings_from_env({})
        self.assertFalse(settings.enabled)
        self.assertFalse(settings.usable)

    def test_openai_without_a_key_is_unusable(self) -> None:
        settings = settings_from_env({"EMBEDDING_ENABLED": "true"})
        self.assertFalse(settings.usable)
        self.assertIn("OPENAI_API_KEY", settings.unsupported)

    def test_openai_with_a_key_is_usable(self) -> None:
        settings = settings_from_env(
            {"EMBEDDING_ENABLED": "true", "OPENAI_API_KEY": "sk-x"}
        )
        self.assertTrue(settings.usable)
        self.assertEqual(settings.base_url, "https://api.openai.com")
        self.assertEqual(settings.dimension, 1536)

    def test_openai_compatible_base_url_is_honoured(self) -> None:
        settings = settings_from_env(
            {
                "EMBEDDING_ENABLED": "true",
                "EMBEDDING_PROVIDER": "openai_compatible",
                "EMBEDDING_BASE_URL": "https://embeddings.internal/",
                "OPENAI_API_KEY": "sk-x",
                "EMBEDDING_MODEL": "custom-model",
                "EMBEDDING_DIMENSION": "384",
            }
        )
        self.assertTrue(settings.usable)
        self.assertEqual(settings.base_url, "https://embeddings.internal")
        self.assertEqual(settings.dimension, 384)

    def test_ollama_needs_no_key_and_defaults_to_loopback(self) -> None:
        settings = settings_from_env(
            {"EMBEDDING_ENABLED": "true", "EMBEDDING_PROVIDER": "ollama", "OPENAI_API_KEY": "unused"}
        )
        self.assertTrue(settings.usable)
        self.assertEqual(settings.base_url, "http://localhost:11434")
        self.assertEqual(settings.api_key, "")

    def test_unknown_provider_cannot_fall_back_to_openai(self) -> None:
        settings = settings_from_env(
            {"EMBEDDING_ENABLED": "true", "EMBEDDING_PROVIDER": "other", "OPENAI_API_KEY": "unused"}
        )
        self.assertFalse(settings.usable)
        self.assertEqual(settings.api_key, "")

    def test_known_model_dimensions_are_inferred(self) -> None:
        for model, dimension in (
            ("text-embedding-3-large", 3072),
            ("nomic-embed-text", 768),
            ("mxbai-embed-large", 1024),
            ("all-minilm", 384),
        ):
            settings = settings_from_env({"EMBEDDING_MODEL": model})
            self.assertEqual(settings.dimension, dimension, model)

    def test_unknown_model_falls_back_to_the_default_dimension(self) -> None:
        self.assertEqual(settings_from_env({"EMBEDDING_MODEL": "weird"}).dimension, 1536)

    def test_lunarwing_cloud_is_reported_not_silently_skipped(self) -> None:
        settings = settings_from_env(
            {"EMBEDDING_ENABLED": "true", "EMBEDDING_PROVIDER": "lunarwing_cloud"}
        )
        self.assertFalse(settings.usable)
        self.assertIn("lunarwing_cloud", settings.unsupported)

    def test_non_positive_dimension_is_unusable(self) -> None:
        settings = settings_from_env(
            {
                "EMBEDDING_ENABLED": "true",
                "OPENAI_API_KEY": "sk-x",
                "EMBEDDING_DIMENSION": "0",
            }
        )
        self.assertFalse(settings.usable)
        self.assertIn("not positive", settings.unsupported)


class _Handler(BaseHTTPRequestHandler):
    payload: ClassVar[dict] = {}
    status: int = 200
    seen: ClassVar[dict] = {}

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length) or b"{}")
        _Handler.seen = {"path": self.path, "body": body, "auth": self.headers.get("Authorization")}
        raw = json.dumps(_Handler.payload).encode()
        self.send_response(_Handler.status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def log_message(self, *args: object) -> None:
        return


class EmbedBatchTest(unittest.TestCase):
    def _serve(self, payload: dict, status: int = 200) -> tuple[HTTPServer, str]:
        _Handler.payload = payload
        _Handler.status = status
        server = HTTPServer(("127.0.0.1", 0), _Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        return server, f"http://127.0.0.1:{server.server_address[1]}"

    def _openai(self, base: str, dimension: int = 3) -> EmbeddingSettings:
        return EmbeddingSettings(
            enabled=True,
            provider="openai",
            model="m",
            dimension=dimension,
            base_url=base,
            api_key="sk-secret",
        )

    def test_openai_shape_is_parsed(self) -> None:
        server, base = self._serve({"data": [{"embedding": [1.0, 2.0, 3.0]}]})
        try:
            vectors = embed_batch(self._openai(base), ["hello"])
        finally:
            server.shutdown()
            server.server_close()
        self.assertEqual(vectors, [[1.0, 2.0, 3.0]])
        self.assertEqual(_Handler.seen["path"], "/v1/embeddings")
        self.assertEqual(_Handler.seen["auth"], "Bearer sk-secret")
        self.assertEqual(_Handler.seen["body"]["input"], ["hello"])

    def test_ollama_shape_is_parsed(self) -> None:
        server, base = self._serve({"embeddings": [[0.5, 0.25, 0.125]]})
        settings = EmbeddingSettings(
            enabled=True,
            provider="ollama",
            model="nomic-embed-text",
            dimension=3,
            base_url=base,
            api_key="unused",
        )
        try:
            vectors = embed_batch(settings, ["hello"])
        finally:
            server.shutdown()
            server.server_close()
        self.assertEqual(vectors, [[0.5, 0.25, 0.125]])
        self.assertEqual(_Handler.seen["path"], "/api/embed")
        self.assertIsNone(_Handler.seen["auth"])

    def test_dimension_mismatch_is_an_error(self) -> None:
        server, base = self._serve({"data": [{"embedding": [1.0, 2.0]}]})
        try:
            with self.assertRaises(EmbeddingError) as ctx:
                embed_batch(self._openai(base), ["hello"])
        finally:
            server.shutdown()
            server.server_close()
        self.assertIn("expected 3", str(ctx.exception))

    def test_missing_vectors_are_an_error(self) -> None:
        server, base = self._serve({"data": []})
        try:
            with self.assertRaises(EmbeddingError):
                embed_batch(self._openai(base), ["hello"])
        finally:
            server.shutdown()
            server.server_close()


    def test_http_error_is_an_error_without_the_key(self) -> None:
        server, base = self._serve({"error": "nope"}, status=500)
        try:
            with self.assertRaises(EmbeddingError) as ctx:
                embed_batch(self._openai(base), ["hello"])
        finally:
            server.shutdown()
            server.server_close()
        self.assertNotIn("sk-secret", str(ctx.exception))

    def test_non_json_response_is_an_error(self) -> None:
        class _NotJson(_Handler):
            def do_POST(self) -> None:
                raw = b"<html>not json</html>"
                self.send_response(200)
                self.send_header("Content-Type", "text/html")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        server = HTTPServer(("127.0.0.1", 0), _NotJson)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        base = f"http://127.0.0.1:{server.server_address[1]}"
        try:
            with self.assertRaises(EmbeddingError) as ctx:
                embed_batch(self._openai(base), ["hello"])
        finally:
            server.shutdown()
            server.server_close()
        self.assertIn("not JSON", str(ctx.exception))

    def test_unreachable_endpoint_is_an_error_without_the_key(self) -> None:
        settings = self._openai("http://127.0.0.1:9")
        with self.assertRaises(EmbeddingError) as ctx:
            embed_batch(settings, ["hello"])
        self.assertNotIn("sk-secret", str(ctx.exception))

    def test_unusable_settings_refuse_before_dialling(self) -> None:
        with self.assertRaises(EmbeddingError):
            embed_batch(EmbeddingSettings(enabled=False), ["hello"])

    def test_oversized_input_is_refused(self) -> None:
        settings = EmbeddingSettings(enabled=True, provider="ollama", dimension=3)
        with self.assertRaises(EmbeddingError) as ctx:
            embed_batch(settings, ["x" * 40_000])
        self.assertIn("rejects it", str(ctx.exception))

    def test_empty_batch_short_circuits(self) -> None:
        self.assertEqual(embed_batch(EmbeddingSettings(enabled=True), []), [])


if __name__ == "__main__":
    unittest.main()


class MultiChunkValidationTest(unittest.TestCase):
    """A batch is validated as a unit — one bad vector yields no vectors.

    Run 892 measured 0/3 embeddings and one warning for a document whose middle
    vector was short, then 1/1 for the next document, in both response shapes.
    Stubbing ``embed_batch`` itself reports 2/3 because it skips
    ``_check_vectors`` entirely, so these cases go through the real validator
    with only ``_post`` mocked.
    """

    GOOD = [1.0, 2.0, 3.0]
    TEXTS = ["one", "two", "three"]

    def _settings(self, provider: str = "openai") -> EmbeddingSettings:
        return EmbeddingSettings(
            enabled=True,
            provider=provider,
            model="m",
            dimension=3,
            base_url="http://127.0.0.1:9",
            api_key="sk-secret",
        )

    def _openai_payload(self, vectors: list[object]) -> dict:
        return {"data": [{"embedding": vector} for vector in vectors]}

    def _ollama_payload(self, vectors: list[object]) -> dict:
        return {"embeddings": vectors}

    def _embed(self, payload: dict, provider: str = "openai") -> list[list[float]]:
        with mock.patch("hermes_kawarimi.embeddings._post", return_value=payload):
            return embed_batch(self._settings(provider), list(self.TEXTS))

    def test_one_short_vector_fails_the_whole_batch(self) -> None:
        vectors: list[object] = [self.GOOD, [1.0, 2.0], self.GOOD]
        for provider, payload in (
            ("openai", self._openai_payload(vectors)),
            ("ollama", self._ollama_payload(vectors)),
        ):
            with self.subTest(provider=provider):
                with self.assertRaises(EmbeddingError) as ctx:
                    self._embed(payload, provider)
                self.assertIn("expected 3", str(ctx.exception))
                self.assertNotIn("sk-secret", str(ctx.exception))

    def test_one_invalid_component_fails_the_whole_batch(self) -> None:
        for bad in ("x", True, None, float("nan"), float("inf"), 1e39):
            vectors: list[object] = [self.GOOD, [1.0, bad, 3.0], self.GOOD]
            with self.subTest(component=bad):
                with self.assertRaises(EmbeddingError) as ctx:
                    self._embed(self._openai_payload(vectors))
                self.assertIn("invalid embedding component", str(ctx.exception))

    def test_the_good_vectors_of_a_partly_bad_response_are_not_returned(self) -> None:
        """No partial result: the caller cannot accidentally embed 2 of 3."""
        vectors: list[object] = [self.GOOD, [1.0, 2.0], self.GOOD]
        with self.assertRaises(EmbeddingError):
            self._embed(self._openai_payload(vectors))

    def test_a_clean_batch_still_returns_every_vector(self) -> None:
        vectors: list[object] = [self.GOOD, [4.0, 5.0, 6.0], [7.0, 8.0, 9.0]]
        self.assertEqual(
            self._embed(self._openai_payload(vectors)),
            [[1.0, 2.0, 3.0], [4.0, 5.0, 6.0], [7.0, 8.0, 9.0]],
        )

    def test_a_failed_document_does_not_affect_the_next_one(self) -> None:
        bad: list[object] = [self.GOOD, [1.0, 2.0], self.GOOD]
        with self.assertRaises(EmbeddingError):
            self._embed(self._openai_payload(bad))
        with mock.patch(
            "hermes_kawarimi.embeddings._post",
            return_value=self._openai_payload([self.GOOD]),
        ):
            self.assertEqual(embed_batch(self._settings(), ["next"]), [self.GOOD])

    def test_a_vector_count_mismatch_is_refused_before_any_component_check(self) -> None:
        """A provider answering 2 vectors for 3 inputs is not partly usable."""
        with self.assertRaises(EmbeddingError) as ctx:
            self._embed(self._openai_payload([self.GOOD, self.GOOD]))
        self.assertIn("no usable embedding list", str(ctx.exception))

    def test_the_importer_settings_decide_the_expected_dimension(self) -> None:
        """``settings.dimension`` is what a returned vector is measured against.

        This layer still calls the provider — a *configured* mismatch is refused
        before any request or write by ``libsql_store._check_vector_index``,
        which ``libsql_store_tests`` pins separately.
        """
        settings = self._settings()
        settings.dimension = 4
        with mock.patch(
            "hermes_kawarimi.embeddings._post",
            return_value=self._openai_payload([self.GOOD, self.GOOD, self.GOOD]),
        ):
            with self.assertRaises(EmbeddingError) as ctx:
                embed_batch(settings, list(self.TEXTS))
        self.assertIn("expected 4", str(ctx.exception))
