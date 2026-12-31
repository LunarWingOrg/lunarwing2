"""Unit tests for the managed libSQL path assessment. No root, no database.

The refusal controls are the point: a PostgreSQL tenant must keep importing
exactly as before, and every unsupported configuration must stay fail-closed
with a reason that names the prerequisite.
"""

from __future__ import annotations

import unittest

from hermes_kawarimi import libsql_path


def _postgres_env(**overrides: str) -> dict[str, str]:
    env = {
        "DATABASE_BACKEND": "postgres",
        "DATABASE_URL": "postgres://example",
        "SECRETS_MASTER_KEY": "key",
        "LUNARWING_OWNER_ID": "owner",
    }
    env.update(overrides)
    return env


def _libsql_env(**overrides: str) -> dict[str, str]:
    env = _postgres_env(DATABASE_BACKEND="libsql", LIBSQL_PATH="/srv/t/lunarwing.db")
    env.update(overrides)
    return env


class ClassifyTest(unittest.TestCase):
    def test_absent_backend_defaults_to_postgres(self) -> None:
        env = _postgres_env()
        del env["DATABASE_BACKEND"]
        self.assertEqual(libsql_path.classify(env), libsql_path.POSTGRES)

    def test_postgres_is_postgres(self) -> None:
        self.assertEqual(libsql_path.classify(_postgres_env()), libsql_path.POSTGRES)

    def test_case_and_padding_do_not_widen_acceptance(self) -> None:
        # Only the canonical spelling is populated; the runtime's aliases are
        # deliberately not adopted (the dialect handling is untested for them).
        self.assertEqual(
            libsql_path.classify(_postgres_env(DATABASE_BACKEND="  POSTGRES  ")),
            libsql_path.POSTGRES,
        )
        for raw in ("postgresql", "pg"):
            with self.subTest(raw=raw):
                self.assertEqual(
                    libsql_path.classify(_postgres_env(DATABASE_BACKEND=raw)),
                    libsql_path.UNKNOWN,
                )

    def test_unknown_backend_is_never_treated_as_libsql(self) -> None:
        reason = libsql_path.refusal(_postgres_env(DATABASE_BACKEND="mysql")) or ""
        self.assertIn("require DATABASE_BACKEND=postgres", reason)
        self.assertIn("not the canonical", reason)

    def test_runtime_libsql_aliases_are_local(self) -> None:
        for raw in ("libsql", "turso", "sqlite"):
            with self.subTest(raw=raw):
                self.assertEqual(
                    libsql_path.classify(_libsql_env(DATABASE_BACKEND=raw)),
                    libsql_path.LIBSQL_LOCAL,
                )

    def test_replica_url_wins_over_the_backend_field(self) -> None:
        self.assertEqual(
            libsql_path.classify(_libsql_env(LIBSQL_URL="libsql://example.turso.io")),
            libsql_path.LIBSQL_REMOTE,
        )

    def test_replica_url_is_never_guessed_away_on_a_postgres_env(self) -> None:
        env = _postgres_env(LIBSQL_URL="libsql://example.turso.io")
        self.assertEqual(libsql_path.classify(env), libsql_path.LIBSQL_REMOTE)

    def test_blank_replica_url_is_not_a_replica(self) -> None:
        env = _libsql_env(LIBSQL_URL="   ")
        self.assertEqual(libsql_path.classify(env), libsql_path.LIBSQL_LOCAL)


class PostgresAcceptanceTest(unittest.TestCase):
    """PostgreSQL acceptance must not move: V9 left ``vector`` unconstrained."""

    def test_postgres_is_supported(self) -> None:
        assessment = libsql_path.assess(_postgres_env())
        self.assertTrue(assessment.supported)
        self.assertIsNone(assessment.refusal)

    def test_postgres_ignores_embedding_parity_values(self) -> None:
        # A libSQL-only concern; a PostgreSQL tenant must keep importing.
        for overrides in (
            {"EMBEDDING_ENABLED": "yes"},
            {"EMBEDDING_ENABLED": "true", "EMBEDDING_DIMENSION": "0"},
            {"EMBEDDING_ENABLED": "true", "EMBEDDING_MODEL": "all-minilm"},
        ):
            with self.subTest(overrides=overrides):
                assessment = libsql_path.assess(_postgres_env(**overrides))
                self.assertTrue(assessment.supported)
                self.assertIsNone(assessment.refusal)
                self.assertEqual(assessment.parity_errors, [])

    def test_refusal_helper_accepts_postgres(self) -> None:
        self.assertIsNone(libsql_path.refusal(_postgres_env()))


class RefusalTest(unittest.TestCase):
    def test_local_libsql_is_refused_with_the_legacy_reason(self) -> None:
        reason = libsql_path.refusal(_libsql_env()) or ""
        self.assertIn("require DATABASE_BACKEND=postgres", reason)
        self.assertIn("libSQL tenants are unsupported", reason)

    def test_remote_replica_is_refused(self) -> None:
        env = _libsql_env(LIBSQL_URL="libsql://example.turso.io")
        reason = libsql_path.refusal(env) or ""
        self.assertIn("remote replicas", reason)

    def test_remote_replica_on_a_postgres_env_is_still_refused(self) -> None:
        reason = libsql_path.refusal(_postgres_env(LIBSQL_URL="libsql://x")) or ""
        self.assertIn("remote replicas", reason)

    def test_refusal_counts_the_open_prerequisites(self) -> None:
        assessment = libsql_path.assess(_libsql_env())
        self.assertFalse(assessment.supported)
        reason = assessment.refusal or ""
        self.assertIn(f"{len(assessment.gaps)} prerequisite(s) still open", reason)

    def test_force_does_not_change_the_classification(self) -> None:
        # The env decides, not the flag: preflight passes --force and reuses
        # the tenant's existing env, which is what this assessment reads.
        self.assertFalse(libsql_path.assess(_libsql_env()).supported)


class VectorIndexDimensionTest(unittest.TestCase):
    """Mirrors ic/src/db/libsql/workspace.rs::resolve_embedding_dimension."""

    def test_disabled_means_no_index(self) -> None:
        self.assertIsNone(libsql_path.vector_index_dimension({}))
        self.assertIsNone(libsql_path.vector_index_dimension({"EMBEDDING_ENABLED": "false"}))

    def test_only_runtime_truthy_values_enable_the_index(self) -> None:
        for raw in ("true", "TRUE", "1"):
            with self.subTest(raw=raw):
                self.assertEqual(
                    libsql_path.vector_index_dimension({"EMBEDDING_ENABLED": raw}), 1536
                )
        for raw in ("yes", "on", "enabled", ""):
            with self.subTest(raw=raw):
                self.assertIsNone(libsql_path.vector_index_dimension({"EMBEDDING_ENABLED": raw}))

    def test_explicit_positive_dimension_wins(self) -> None:
        env = {
            "EMBEDDING_ENABLED": "true",
            "EMBEDDING_DIMENSION": "384",
            "EMBEDDING_MODEL": "nomic-embed-text",
        }
        self.assertEqual(libsql_path.vector_index_dimension(env), 384)

    def test_known_model_default(self) -> None:
        env = {"EMBEDDING_ENABLED": "true", "EMBEDDING_MODEL": "all-minilm"}
        self.assertEqual(libsql_path.vector_index_dimension(env), 384)

    def test_unknown_model_falls_back_to_the_default(self) -> None:
        env = {"EMBEDDING_ENABLED": "true", "EMBEDDING_MODEL": "qwen3-embedding-4b-q8"}
        self.assertEqual(libsql_path.vector_index_dimension(env), 1536)

    def test_absent_model_uses_the_runtime_default_model(self) -> None:
        self.assertEqual(libsql_path.vector_index_dimension({"EMBEDDING_ENABLED": "1"}), 1536)

    def test_unparseable_or_non_positive_dimension_falls_back_to_the_model(self) -> None:
        for raw in ("0", "-1", "abc", ""):
            with self.subTest(raw=raw):
                env = {
                    "EMBEDDING_ENABLED": "true",
                    "EMBEDDING_DIMENSION": raw,
                    "EMBEDDING_MODEL": "mxbai-embed-large",
                }
                self.assertEqual(libsql_path.vector_index_dimension(env), 1024)


class ParityTest(unittest.TestCase):
    def test_clean_env_has_no_parity_errors(self) -> None:
        env = {"EMBEDDING_ENABLED": "true", "EMBEDDING_MODEL": "all-minilm"}
        self.assertEqual(libsql_path.parity_errors(env), [])

    def test_looser_truthy_value_is_flagged(self) -> None:
        errors = libsql_path.parity_errors({"EMBEDDING_ENABLED": "yes"})
        self.assertEqual(len(errors), 1)
        self.assertIn("not a runtime truthy value", errors[0])

    def test_non_positive_dimension_is_flagged(self) -> None:
        env = {"EMBEDDING_ENABLED": "true", "EMBEDDING_DIMENSION": "0"}
        errors = libsql_path.parity_errors(env)
        self.assertTrue(any("not positive" in err for err in errors))

    def test_dimension_mismatch_is_flagged(self) -> None:
        # The importer refuses to embed at dimension 0 while the runtime would
        # build an F32_BLOB(1536) column.
        env = {"EMBEDDING_ENABLED": "true", "EMBEDDING_DIMENSION": "0"}
        errors = libsql_path.parity_errors(env)
        self.assertTrue(any("does not match" in err for err in errors))

    def test_matching_explicit_dimension_is_not_flagged(self) -> None:
        env = {
            "EMBEDDING_ENABLED": "true",
            "EMBEDDING_DIMENSION": "384",
            "EMBEDDING_MODEL": "all-minilm",
        }
        self.assertEqual(libsql_path.parity_errors(env), [])


class ReplicaGapTest(unittest.TestCase):
    def test_local_tenant_has_no_replica_gaps(self) -> None:
        self.assertEqual(libsql_path.replica_gaps(_libsql_env()), [])

    def test_replica_needs_the_cargo_feature_and_a_sync_check(self) -> None:
        gaps = libsql_path.replica_gaps(_libsql_env(LIBSQL_URL="libsql://x", LIBSQL_AUTH_TOKEN="t"))
        self.assertEqual(len(gaps), 2)
        self.assertTrue(any("libsql-remote-replica" in gap for gap in gaps))
        self.assertTrue(any("sync primitive" in gap for gap in gaps))

    def test_replica_without_a_token_names_the_token(self) -> None:
        gaps = libsql_path.replica_gaps(_libsql_env(LIBSQL_URL="libsql://x"))
        self.assertEqual(len(gaps), 3)
        self.assertTrue(any("LIBSQL_AUTH_TOKEN" in gap for gap in gaps))


class LoaderIntegrationTest(unittest.TestCase):
    """The loader must refuse through libsql_path, before it provisions."""

    def _libsql_env(self) -> dict[str, str]:
        return {
            "DATABASE_BACKEND": "libsql",
            "LIBSQL_PATH": "/srv/t/lunarwing.db",
            "SECRETS_MASTER_KEY": "key",
            "LUNARWING_OWNER_ID": "owner",
        }

    def test_check_tenant_env_refuses_local_libsql(self) -> None:
        from hermes_kawarimi import loader

        reason = loader._check_tenant_env(self._libsql_env()) or ""
        self.assertIn("require DATABASE_BACKEND=postgres", reason)
        self.assertIn("libSQL tenants are unsupported", reason)

    def test_check_tenant_env_still_requires_the_postgres_keys(self) -> None:
        from hermes_kawarimi import loader

        env = {
            "DATABASE_BACKEND": "postgres",
            "SECRETS_MASTER_KEY": "key",
            "LUNARWING_OWNER_ID": "owner",
        }
        self.assertIn("DATABASE_URL", loader._check_tenant_env(env) or "")

    def test_check_tenant_env_accepts_a_complete_postgres_env(self) -> None:
        from hermes_kawarimi import loader

        env = _postgres_env()
        self.assertIsNone(loader._check_tenant_env(env))

    def test_preflight_refuses_before_provisioning_on_reuse(self) -> None:
        import os
        from unittest import mock

        from hermes_kawarimi import loader
        from hermes_kawarimi.config import ImportPlan

        with (
            mock.patch.object(os, "geteuid", return_value=0),
            mock.patch.object(loader.secrets_ops, "ensure_dependencies", return_value=True),
            mock.patch.object(loader.secrets_ops, "list_tenants", return_value=["kageho"]),
            mock.patch.object(
                loader.secrets_ops, "parse_tenant_env", return_value=self._libsql_env()
            ),
            self.assertRaisesRegex(loader.ImportError_, "DATABASE_BACKEND=postgres"),
        ):
            loader.preflight(ImportPlan(tenant="kageho", force=True, apply=True))


class PrerequisiteTest(unittest.TestCase):
    """Every gap must name what has to change, not just that it is unsupported."""

    def test_provisioning_gaps_name_mt_admin(self) -> None:
        joined = " ".join(libsql_path.PROVISION_GAPS)
        self.assertIn("06-env-generation.sh", joined)
        self.assertIn("start-pg", joined)

    def test_write_gaps_name_the_vector_index_and_the_driver(self) -> None:
        joined = " ".join(libsql_path.WRITE_GAPS)
        self.assertIn("libsql_vector_idx", joined)
        self.assertIn("requirements.txt", joined)

    def test_write_gaps_name_the_confirmed_conflict_target_mismatch(self) -> None:
        joined = " ".join(libsql_path.WRITE_GAPS)
        self.assertIn("idx_memory_documents_unique_path", joined)
        self.assertIn("COALESCE(agent_id, '')", joined)

    def test_write_gaps_name_the_missing_write_order_column(self) -> None:
        joined = " ".join(libsql_path.WRITE_GAPS)
        self.assertIn("write_order", joined)

    def test_local_assessment_carries_dimension_and_parity(self) -> None:
        env = _libsql_env(EMBEDDING_ENABLED="true", EMBEDDING_MODEL="all-minilm")
        assessment = libsql_path.assess(env)
        self.assertEqual(assessment.vector_dimension, 384)
        self.assertEqual(assessment.parity_errors, [])
        self.assertGreaterEqual(len(assessment.gaps), len(libsql_path.PROVISION_GAPS))


if __name__ == "__main__":
    unittest.main()
