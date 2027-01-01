"""Unit tests for the managed libSQL path assessment. No root, no database.

The refusal controls are the point: a PostgreSQL tenant must keep importing
exactly as before, and every unsupported configuration must stay fail-closed
with a reason that names the prerequisite.
"""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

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
    """A libSQL env as mt-admin renders one: backend, path and the marker.

    ``LUNARWING_MT_DATABASE_BACKEND`` is what makes it deliberately provisioned
    (ic/scripts/mt-admin-lib/06-env-generation.sh); drop it to get the
    unprovisioned shape that must stay refused.
    """
    env = _postgres_env(
        DATABASE_BACKEND="libsql",
        LIBSQL_PATH="/srv/t/lunarwing.db",
        LUNARWING_MT_DATABASE_BACKEND="libsql-local",
    )
    env.update(overrides)
    return env


def _unprovisioned_libsql_env(**overrides: str) -> dict[str, str]:
    env = _libsql_env()
    del env[libsql_path.PROVISIONED_MARKER]
    env.update(overrides)
    return env


class ClassifyTest(unittest.TestCase):
    def test_absent_backend_defaults_to_postgres(self) -> None:
        env = _postgres_env()
        del env["DATABASE_BACKEND"]
        self.assertEqual(libsql_path.classify(env), libsql_path.POSTGRES)

    def test_postgres_is_postgres(self) -> None:
        self.assertEqual(libsql_path.classify(_postgres_env()), libsql_path.POSTGRES)

    def test_case_is_normalized_but_padding_is_not_accepted(self) -> None:
        # ``DatabaseBackend::from_str`` lowercases and never trims, so a padded
        # value is a spelling the daemon rejects at startup: classifying it as
        # importable would populate a tenant that cannot boot. PostgreSQL also
        # stays strict in the other direction — only the canonical spelling is
        # populated, because the importer's PostgreSQL dialect was never
        # exercised against the runtime's aliases. The libSQL alias set is
        # deliberately different; see
        # test_runtime_libsql_aliases_are_local_only_when_provisioned.
        self.assertEqual(
            libsql_path.classify(_postgres_env(DATABASE_BACKEND="POSTGRES")),
            libsql_path.POSTGRES,
        )
        for raw in ("  POSTGRES  ", " postgres", "postgres ", "postgresql", "pg"):
            with self.subTest(raw=raw):
                self.assertEqual(
                    libsql_path.classify(_postgres_env(DATABASE_BACKEND=raw)),
                    libsql_path.UNKNOWN,
                )

    def test_empty_backend_is_the_runtimes_own_default(self) -> None:
        """``optional_env`` skips an *empty* value, so the daemon stays on PG."""
        self.assertEqual(
            libsql_path.classify(_postgres_env(DATABASE_BACKEND="")),
            libsql_path.POSTGRES,
        )

    def test_whitespace_only_backend_is_a_daemon_startup_error(self) -> None:
        """Not empty, so ``from_str`` parses it and fails — never populate."""
        for raw in ("   ", "\t", "\n"):
            with self.subTest(raw=raw):
                self.assertEqual(
                    libsql_path.classify(_postgres_env(DATABASE_BACKEND=raw)),
                    libsql_path.UNKNOWN,
                )

    def test_libsql_spelling_is_normalized_but_the_marker_still_decides(self) -> None:
        """The marker decides, not the spelling; case applies, padding does not."""
        for raw in ("LIBSQL", "Turso", "SQLite"):
            with self.subTest(raw=raw):
                self.assertEqual(
                    libsql_path.classify(_libsql_env(DATABASE_BACKEND=raw)),
                    libsql_path.LIBSQL_LOCAL,
                )
                self.assertEqual(
                    libsql_path.classify(_unprovisioned_libsql_env(DATABASE_BACKEND=raw)),
                    libsql_path.UNKNOWN,
                )

    def test_padded_libsql_spelling_is_refused_like_the_runtime_refuses_it(self) -> None:
        """A padded alias is not a spelling ``from_str`` parses."""
        for raw in ("  LIBSQL  ", " libsql", "turso ", " SQLite"):
            with self.subTest(raw=raw):
                self.assertEqual(
                    libsql_path.classify(_libsql_env(DATABASE_BACKEND=raw)),
                    libsql_path.UNKNOWN,
                )

    def test_unknown_backend_is_never_treated_as_libsql(self) -> None:
        reason = libsql_path.refusal(_postgres_env(DATABASE_BACKEND="mysql")) or ""
        self.assertIn("require DATABASE_BACKEND=postgres", reason)
        self.assertIn("not the canonical", reason)

    def test_provisioned_libsql_is_local(self) -> None:
        self.assertEqual(
            libsql_path.classify(_libsql_env()), libsql_path.LIBSQL_LOCAL
        )

    def test_provisioned_marker_is_required_for_local(self) -> None:
        """Only mt-admin's deliberate choice makes a libSQL env importable."""
        self.assertEqual(
            libsql_path.classify(_unprovisioned_libsql_env()), libsql_path.UNKNOWN
        )
        for raw in ("postgres", "", "libsql", "LIBSQL-LOCAL"):
            with self.subTest(marker=raw):
                env = _libsql_env()
                env[libsql_path.PROVISIONED_MARKER] = raw
                self.assertEqual(libsql_path.classify(env), libsql_path.UNKNOWN)

    def test_runtime_libsql_aliases_are_local_only_when_provisioned(self) -> None:
        for raw in ("libsql", "turso", "sqlite"):
            with self.subTest(raw=raw):
                self.assertEqual(
                    libsql_path.classify(_libsql_env(DATABASE_BACKEND=raw)),
                    libsql_path.LIBSQL_LOCAL,
                )
                self.assertEqual(
                    libsql_path.classify(
                        _unprovisioned_libsql_env(DATABASE_BACKEND=raw)
                    ),
                    libsql_path.UNKNOWN,
                )

    def test_replica_url_wins_over_the_backend_field(self) -> None:
        self.assertEqual(
            libsql_path.classify(_libsql_env(LIBSQL_URL="libsql://example.turso.io")),
            libsql_path.LIBSQL_REMOTE,
        )

    def test_replica_url_is_never_guessed_away_on_a_postgres_env(self) -> None:
        env = _postgres_env(LIBSQL_URL="libsql://example.turso.io")
        self.assertEqual(libsql_path.classify(env), libsql_path.LIBSQL_REMOTE)

    def test_empty_replica_url_is_not_a_replica(self) -> None:
        env = _libsql_env(LIBSQL_URL="")
        self.assertEqual(libsql_path.classify(env), libsql_path.LIBSQL_LOCAL)

    def test_whitespace_replica_url_is_still_a_replica(self) -> None:
        """``optional_env`` only skips an *empty* value, so the daemon asks for one."""
        env = _libsql_env(LIBSQL_URL="   ")
        self.assertEqual(libsql_path.classify(env), libsql_path.LIBSQL_REMOTE)
        self.assertIsNotNone(libsql_path.refusal(env))
        self.assertTrue(
            any("LIBSQL_AUTH_TOKEN" in gap for gap in libsql_path.replica_gaps(env))
        )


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
    def test_provisioned_libsql_is_accepted(self) -> None:
        self.assertIsNone(libsql_path.refusal(_libsql_env()))
        self.assertTrue(libsql_path.assess(_libsql_env()).supported)

    def test_unprovisioned_libsql_is_refused(self) -> None:
        reason = libsql_path.refusal(_unprovisioned_libsql_env()) or ""
        self.assertIn("require DATABASE_BACKEND=postgres", reason)
        self.assertIn("not the canonical", reason)

    def test_remote_replica_is_refused(self) -> None:
        env = _libsql_env(LIBSQL_URL="libsql://example.turso.io")
        reason = libsql_path.refusal(env) or ""
        self.assertIn("remote replicas", reason)

    def test_remote_replica_is_refused_even_when_provisioned(self) -> None:
        """mt-admin provisions no replica, so a marked replica env is refused."""
        env = _libsql_env(LIBSQL_URL="libsql://example.turso.io")
        reason = libsql_path.refusal(env) or ""
        self.assertIn("remote replicas", reason)
        self.assertFalse(libsql_path.assess(env).supported)

    def test_remote_replica_on_a_postgres_env_is_still_refused(self) -> None:
        reason = libsql_path.refusal(_postgres_env(LIBSQL_URL="libsql://x")) or ""
        self.assertIn("remote replicas", reason)

    def test_refusal_counts_the_open_prerequisites(self) -> None:
        assessment = libsql_path.assess(
            _libsql_env(LIBSQL_URL="libsql://x", LIBSQL_AUTH_TOKEN="t")
        )
        self.assertFalse(assessment.supported)
        reason = assessment.refusal or ""
        self.assertIn(f"{len(assessment.gaps)} prerequisite(s) still open", reason)

    def test_force_does_not_change_the_classification(self) -> None:
        # The env decides, not the flag: preflight passes --force and reuses
        # the tenant's existing env, which is what this assessment reads.
        self.assertFalse(libsql_path.assess(_unprovisioned_libsql_env()).supported)


class VectorIndexDimensionTest(unittest.TestCase):
    """Mirrors ic/src/db/libsql/workspace.rs::resolve_embedding_dimension."""

    def test_disabled_means_no_index(self) -> None:
        self.assertIsNone(libsql_path.vector_index_dimension({}))
        self.assertIsNone(
            libsql_path.vector_index_dimension({"EMBEDDING_ENABLED": "false"})
        )

    def test_only_runtime_truthy_values_enable_the_index(self) -> None:
        for raw in ("true", "TRUE", "1"):
            with self.subTest(raw=raw):
                self.assertEqual(
                    libsql_path.vector_index_dimension({"EMBEDDING_ENABLED": raw}), 1536
                )
        for raw in ("yes", "on", "enabled", "", " true ", "1 "):
            with self.subTest(raw=raw):
                self.assertIsNone(
                    libsql_path.vector_index_dimension({"EMBEDDING_ENABLED": raw})
                )

    def test_explicit_positive_dimension_wins(self) -> None:
        env = {
            "EMBEDDING_ENABLED": "true",
            "EMBEDDING_DIMENSION": "384",
            "EMBEDDING_MODEL": "nomic-embed-text",
        }
        self.assertEqual(libsql_path.vector_index_dimension(env), 384)

    def test_migration_accepts_an_optional_plus_and_leading_zeroes(self) -> None:
        for raw in ("+384", "00384", "+00384"):
            with self.subTest(raw=raw):
                env = {"EMBEDDING_ENABLED": "1", "EMBEDDING_DIMENSION": raw}
                self.assertEqual(libsql_path.vector_index_dimension(env), 384)
                self.assertEqual(libsql_path.parity_errors(env), [])

    def test_known_model_default(self) -> None:
        env = {"EMBEDDING_ENABLED": "true", "EMBEDDING_MODEL": "all-minilm"}
        self.assertEqual(libsql_path.vector_index_dimension(env), 384)

    def test_unknown_model_falls_back_to_the_default(self) -> None:
        env = {"EMBEDDING_ENABLED": "true", "EMBEDDING_MODEL": "qwen3-embedding-4b-q8"}
        self.assertEqual(libsql_path.vector_index_dimension(env), 1536)

    def test_absent_model_uses_the_runtime_default_model(self) -> None:
        self.assertEqual(
            libsql_path.vector_index_dimension({"EMBEDDING_ENABLED": "1"}), 1536
        )

    def test_invalid_dimension_falls_back_to_the_model(self) -> None:
        for raw in ("0", "-1", "abc", "", "+", "++1", "3_84", " 384 ", "３８４"):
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

    def test_disabled_on_both_sides_skips_dimension_checks(self) -> None:
        for enabled in ("", "false", "0", "off", "no", "disabled", "unknown"):
            for dim in ("0", "-1", "3_84", "65537"):
                with self.subTest(enabled=enabled, dim=dim):
                    env = _libsql_env(
                        EMBEDDING_ENABLED=enabled, EMBEDDING_DIMENSION=dim
                    )
                    assessment = libsql_path.assess(env)
                    self.assertIsNone(assessment.vector_dimension)
                    self.assertEqual(assessment.parity_errors, [])

    def test_importer_only_opt_in_is_flagged(self) -> None:
        for raw in ("yes", "ON", " true ", "1 "):
            with self.subTest(raw=raw):
                errors = libsql_path.parity_errors({"EMBEDDING_ENABLED": raw})
                self.assertEqual(len(errors), 1)
                self.assertIn("EMBEDDING_ENABLED", errors[0])
                self.assertIn("skips vector index setup", errors[0])

    def test_non_positive_dimension_is_flagged(self) -> None:
        for raw in ("0", "-1"):
            with self.subTest(raw=raw):
                env = {"EMBEDDING_ENABLED": "true", "EMBEDDING_DIMENSION": raw}
                errors = libsql_path.parity_errors(env)
                self.assertEqual(len(errors), 1)
                self.assertIn("not positive", errors[0])
                self.assertIn("1536", errors[0])

    def test_dimension_mismatch_is_flagged(self) -> None:
        for raw in ("3_84", " 384 ", "３８４"):
            with self.subTest(raw=raw):
                env = _libsql_env(
                    EMBEDDING_ENABLED="true",
                    EMBEDDING_MODEL="mxbai-embed-large",
                    EMBEDDING_DIMENSION=raw,
                )
                assessment = libsql_path.assess(env)
                self.assertEqual(assessment.vector_dimension, 1024)
                self.assertEqual(len(assessment.parity_errors), 1)
                self.assertIn("libsql_vector_idx", assessment.parity_errors[0])
                self.assertIn("1024", assessment.parity_errors[0])
                self.assertIn("384", assessment.parity_errors[0])

    def test_migration_uses_model_name_verbatim(self) -> None:
        env = _libsql_env(EMBEDDING_ENABLED="true", EMBEDDING_MODEL=" all-minilm ")
        self.assertEqual(libsql_path.vector_index_dimension(env), 1536)

    def test_parity_never_refuses_a_provisioned_tenant(self) -> None:
        """The assessment reports parity; the writer decides what it means.

        A **configured** mismatch on a usable importer refuses the tenant in
        ``libsql_store._check_vector_index`` before its first write, and an
        individual mis-sized vector is left NULL for the runtime backfill.
        Neither is decided here, so the env-level assessment stays supported;
        ``libsql_store_tests`` pins both writer outcomes.
        """
        for overrides in (
            {"EMBEDDING_ENABLED": "yes"},
            {"EMBEDDING_ENABLED": "true", "EMBEDDING_DIMENSION": "0"},
            {
                "EMBEDDING_ENABLED": "true",
                "EMBEDDING_MODEL": "mxbai-embed-large",
                "EMBEDDING_DIMENSION": "3_84",
            },
        ):
            with self.subTest(overrides=overrides):
                assessment = libsql_path.assess(_libsql_env(**overrides))
                self.assertTrue(assessment.supported)
                self.assertIsNone(assessment.refusal)
                self.assertEqual(len(assessment.parity_errors), 1)

    def test_matching_fallback_is_not_a_mismatch(self) -> None:
        for raw in ("3_84", "abc"):
            with self.subTest(raw=raw):
                env = _libsql_env(
                    EMBEDDING_ENABLED="1",
                    EMBEDDING_MODEL="all-minilm",
                    EMBEDDING_DIMENSION=raw,
                )
                self.assertEqual(libsql_path.parity_errors(env), [])

    def test_index_limit_is_checked_after_usize_resolution(self) -> None:
        maximum = 2 * sys.maxsize + 1
        for value in (1, 65536, 65537, maximum, maximum + 1):
            with self.subTest(value=value):
                env = _libsql_env(EMBEDDING_ENABLED="1", EMBEDDING_DIMENSION=str(value))
                assessment = libsql_path.assess(env)
                errors = " ".join(assessment.parity_errors)
                if value <= 65536:
                    self.assertEqual(assessment.vector_dimension, value)
                    self.assertEqual(assessment.parity_errors, [])
                elif value <= maximum:
                    self.assertEqual(assessment.vector_dimension, value)
                    self.assertIn("ensure_vector_index", errors)
                    self.assertIn("1..=65536", errors)
                else:
                    self.assertEqual(assessment.vector_dimension, 1536)
                    self.assertIn("does not match", errors)
                    self.assertNotIn("1..=65536", errors)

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
        gaps = libsql_path.replica_gaps(
            _libsql_env(LIBSQL_URL="libsql://x", LIBSQL_AUTH_TOKEN="t")
        )
        self.assertEqual(len(gaps), 2)
        self.assertTrue(any("libsql-remote-replica" in gap for gap in gaps))
        joined = " ".join(gaps)
        for detail in (
            "delegate writes to the primary",
            "shared_db()",
            "sync()",
            "sync_until()",
            "pull frames",
            "fresh replica",
            "restart",
        ):
            self.assertIn(detail, joined)

    def test_replica_without_a_token_names_the_token(self) -> None:
        gaps = libsql_path.replica_gaps(_libsql_env(LIBSQL_URL="libsql://x"))
        self.assertEqual(len(gaps), 3)
        self.assertTrue(any("LIBSQL_AUTH_TOKEN" in gap for gap in gaps))

    def test_whitespace_token_counts_as_present_for_the_runtime(self) -> None:
        """A whitespace token is non-empty, so the runtime takes the replica path."""
        gaps = libsql_path.replica_gaps(
            _libsql_env(LIBSQL_URL="libsql://x", LIBSQL_AUTH_TOKEN="  ")
        )
        self.assertEqual(len(gaps), 2)
        self.assertFalse(any("LIBSQL_AUTH_TOKEN" in gap for gap in gaps))

    def test_empty_url_asks_for_nothing(self) -> None:
        self.assertEqual(libsql_path.replica_gaps(_libsql_env(LIBSQL_URL="")), [])


class LoaderIntegrationTest(unittest.TestCase):
    """The loader must refuse through libsql_path, before it provisions."""

    def _libsql_env(self) -> dict[str, str]:
        """A libSQL env mt-admin never provisioned (no marker)."""
        return {
            "DATABASE_BACKEND": "libsql",
            "LIBSQL_PATH": "/srv/t/lunarwing.db",
            "SECRETS_MASTER_KEY": "key",
            "LUNARWING_OWNER_ID": "owner",
        }

    def _provisioned_libsql_env(self) -> dict[str, str]:
        env = self._libsql_env()
        env[libsql_path.PROVISIONED_MARKER] = "libsql-local"
        return env

    def test_check_tenant_env_refuses_unprovisioned_libsql(self) -> None:
        from hermes_kawarimi import loader

        reason = loader._check_tenant_env(self._libsql_env()) or ""
        self.assertIn("require DATABASE_BACKEND=postgres", reason)
        self.assertIn("not the canonical", reason)

    def test_check_tenant_env_accepts_a_provisioned_libsql_tenant(self) -> None:
        from hermes_kawarimi import loader

        self.assertIsNone(loader._check_tenant_env(self._provisioned_libsql_env()))

    def test_managed_destinations_must_be_absolute(self) -> None:
        from hermes_kawarimi import loader

        for key, env in (
            ("LIBSQL_PATH", _libsql_env(LIBSQL_PATH=" /srv/private/db ")),
            ("LIBSQL_PATH", _libsql_env(LIBSQL_PATH=" ", LUNARWING_BASE_DIR="/srv/t")),
            ("LUNARWING_BASE_DIR", _libsql_env(LIBSQL_PATH="", LUNARWING_BASE_DIR="state")),
            ("SKILLS_DIR", _libsql_env(SKILLS_DIR=" /srv/private/skills ")),
            ("SKILLS_DIR", _postgres_env(SKILLS_DIR="skills")),
            ("LUNARWING_BASE_DIR", _postgres_env(LUNARWING_BASE_DIR="./state")),
        ):
            with self.subTest(key=key, backend=env["DATABASE_BACKEND"]):
                reason = loader._check_tenant_env(env) or ""
                self.assertIn(key, reason)
                self.assertIn("absolute", reason)
                self.assertNotIn("/srv/private", reason)

    def test_empty_overrides_and_unused_postgres_libsql_path_are_ignored(self) -> None:
        from hermes_kawarimi import loader

        env = _libsql_env(LIBSQL_PATH="", LUNARWING_BASE_DIR="/srv/t", SKILLS_DIR="")
        self.assertIsNone(loader._check_tenant_env(env))
        self.assertIsNone(loader._check_tenant_env(_postgres_env(LIBSQL_PATH="unused")))

    def test_default_destinations_share_the_untrimmed_absolute_base(self) -> None:
        from hermes_kawarimi import libsql_store, loader, workspace_files
        from hermes_kawarimi.config import ImportPlan

        base = Path("/srv/t/state ")
        env = _libsql_env(LIBSQL_PATH="", LUNARWING_BASE_DIR=str(base))
        self.assertIsNone(loader._check_tenant_env(env))
        self.assertEqual(libsql_store.resolve_path(env), base / "lunarwing.db")
        self.assertEqual(loader._skills_dir(env, ImportPlan(tenant="t")), base / "skills")
        self.assertEqual(workspace_files.destination_root(env, "t"), base / "workspace")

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

        env = self._libsql_env()
        env.update(EMBEDDING_ENABLED="false", EMBEDDING_DIMENSION="0")
        with (
            mock.patch.object(os, "geteuid", return_value=0),
            mock.patch.object(
                loader.secrets_ops, "ensure_dependencies", return_value=True
            ),
            mock.patch.object(
                loader.secrets_ops, "list_tenants", return_value=["kageho"]
            ),
            mock.patch.object(loader.secrets_ops, "parse_tenant_env", return_value=env),
            self.assertRaisesRegex(
                loader.ImportError_, "DATABASE_BACKEND=postgres"
            ) as refusal,
        ):
            loader.preflight(ImportPlan(tenant="kageho", force=True, apply=True))
        self.assertNotIn("EMBEDDING_", str(refusal.exception))

    def test_preflight_refuses_a_provisioned_replica_on_reuse(self) -> None:
        """A remote replica is refused before anything is provisioned."""
        import os
        from unittest import mock

        from hermes_kawarimi import loader
        from hermes_kawarimi.config import ImportPlan

        env = self._provisioned_libsql_env()
        env["LIBSQL_URL"] = "libsql://example.turso.io"
        with (
            mock.patch.object(os, "geteuid", return_value=0),
            mock.patch.object(
                loader.secrets_ops, "ensure_dependencies", return_value=True
            ),
            mock.patch.object(
                loader.secrets_ops, "list_tenants", return_value=["kageho"]
            ),
            mock.patch.object(loader.secrets_ops, "parse_tenant_env", return_value=env),
            self.assertRaisesRegex(loader.ImportError_, "remote replicas"),
        ):
            loader.preflight(ImportPlan(tenant="kageho", force=True, apply=True))


class PrerequisiteTest(unittest.TestCase):
    """Every gap must name what has to change, not just that it is unsupported."""

    def test_provisioning_gaps_name_mt_admin(self) -> None:
        joined = " ".join(libsql_path.PROVISION_GAPS)
        self.assertIn("06-env-generation.sh", joined)
        self.assertIn("add-tenant --database-backend", joined)
        self.assertIn("LIBSQL_URL", joined)

    def test_provisioning_gaps_no_longer_claim_the_local_path_is_missing(self) -> None:
        """Local provisioning landed; a remote replica's gaps must say so."""
        joined = " ".join(libsql_path.PROVISION_GAPS)
        self.assertNotIn("mt-admin has no backend option", joined)
        self.assertNotIn("renders DATABASE_BACKEND=postgres", joined)
        self.assertNotIn("equivalent of the start-pg", joined)
        self.assertNotIn("needs to render LIBSQL_PATH", joined)

    def test_provisioning_gaps_are_closed_for_a_local_tenant(self) -> None:
        """mt-admin provisions libsql-local, so a local tenant has no gaps."""
        from hermes_kawarimi import libsql_store

        self.assertEqual(libsql_path.assess(_libsql_env()).gaps, [])
        self.assertTrue(callable(libsql_store.populate))

    def test_a_local_tenant_is_not_asked_for_replica_prerequisites(self) -> None:
        self.assertEqual(libsql_path.replica_gaps(_libsql_env()), [])

    def test_write_gaps_no_longer_claim_the_driver_or_the_index_are_missing(self) -> None:
        """libsql_store writes through the driver that maintains libsql_vector_idx."""
        joined = " ".join(libsql_path.WRITE_GAPS)
        self.assertNotIn("no libSQL driver is declared", joined)
        self.assertNotIn("cannot maintain libsql_vector_idx", joined)
        self.assertNotIn("requirements.txt", joined)

    def test_write_gaps_no_longer_claim_the_conflict_target_is_unmatched(self) -> None:
        """libsql_store inserts documents with INSERT OR IGNORE for the NULL-agent row."""
        joined = " ".join(libsql_path.WRITE_GAPS)
        self.assertNotIn("idx_memory_documents_unique_path", joined)
        self.assertNotIn("COALESCE(agent_id, '')", joined)

    def test_write_gaps_name_the_missing_write_order_column(self) -> None:
        joined = " ".join(libsql_path.WRITE_GAPS)
        self.assertIn("write_order", joined)

    def test_write_gaps_still_name_the_managed_path_and_the_primary(self) -> None:
        joined = " ".join(libsql_path.WRITE_GAPS)
        self.assertIn("_populate_libsql", joined)
        self.assertIn("LIBSQL_PATH", joined)
        self.assertIn("primary", joined)

    def test_write_gaps_no_longer_claim_the_managed_path_is_postgres_only(self) -> None:
        """The managed path reaches libsql_store now, so the old claim is gone."""
        joined = " ".join(libsql_path.WRITE_GAPS)
        self.assertNotIn("through psycopg2", joined)
        self.assertNotIn("libsql_store is a separate local writer", joined)

    def test_local_assessment_carries_dimension_and_parity(self) -> None:
        env = _libsql_env(EMBEDDING_ENABLED="true", EMBEDDING_MODEL="all-minilm")
        assessment = libsql_path.assess(env)
        self.assertEqual(assessment.vector_dimension, 384)
        self.assertEqual(assessment.parity_errors, [])
        self.assertEqual(assessment.gaps, [])


if __name__ == "__main__":
    unittest.main()
