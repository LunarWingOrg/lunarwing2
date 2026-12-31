"""``ImportPlan``: every choice for one Hermes -> LunarWing import.

Serializes to/from JSON so an import can be saved and resumed, mirroring
``lunarwing_mt_onboard.import_tenant.ImportConfig``. Defaults are safe: no
writes (``apply=False``) and no service start (``start=False``).
"""

from __future__ import annotations

import json
import os
from dataclasses import dataclass
from pathlib import Path

PlanValue = str | bool


class ImportPlanFormatError(Exception):
    pass


@dataclass
class ImportPlan:
    """Parameters for a single Hermes agent import."""

    source: str = ""  # Hermes home dir (empty => HERMES_HOME env / ~/.hermes)
    tenant: str = ""  # target LunarWing tenant name (also the owner scope)
    apply: bool = False
    start: bool = False
    old_stopped: bool = False
    force: bool = False
    docker_group: bool = False
    with_nanocode: bool = False
    with_pebble: bool = False
    with_opencode: bool = False
    with_kimi: bool = False
    with_toolchains: bool = False
    with_vision: bool = False
    tensorzero_url: str = ""
    llm_model: str = ""
    include_archived: bool = False
    # Extra source directories to copy verbatim (see workspace_files.py).
    # "" means only the default <home>/workspace; a JSON list is a saved plan.
    copy_dirs: str = ""
    # Operator-approved Mem0 API base URL. "" means no API read at all.
    mem0_api_base: str = ""
    # Database backend mt-admin provisions for the tenant: "postgres" (default)
    # or "libsql-local". An empty value means the mt-admin default.
    database_backend: str = ""

    def validate(self) -> str | None:
        if not self.tenant.strip():
            return "tenant name is required"
        if self.with_nanocode:
            return "Nanocode worker is retired; remove it from the saved import plan"
        if self.database_backend.strip() not in ("", "postgres", "libsql-local"):
            return (
                f"unsupported database backend {self.database_backend!r}: mt-admin "
                "provisions 'postgres' or 'libsql-local' only"
            )
        # Reuse the mt-admin-compatible name rules; imported lazily so this
        # module stays importable without the sibling package present.
        try:
            from lunarwing_mt_onboard.config import TenantConfig

            return TenantConfig.validate_name(self.tenant)
        except ImportError:
            return None

    def to_dict(self) -> dict[str, PlanValue]:
        return {
            "source": self.source,
            "tenant": self.tenant,
            "apply": self.apply,
            "start": self.start,
            "old_stopped": self.old_stopped,
            "force": self.force,
            "docker_group": self.docker_group,
            "with_pebble": self.with_pebble,
            "with_opencode": self.with_opencode,
            "with_kimi": self.with_kimi,
            "with_toolchains": self.with_toolchains,
            "with_vision": self.with_vision,
            "tensorzero_url": self.tensorzero_url,
            "llm_model": self.llm_model,
            "include_archived": self.include_archived,
            "copy_dirs": self.copy_dirs,
            "mem0_api_base": self.mem0_api_base,
            "database_backend": self.database_backend,
        }

    def copy_dir_list(self) -> list[str]:
        """The ``--copy-dir`` values, parsed from the saved JSON list.

        A plain string is accepted as a single directory so a hand-written plan
        file stays readable; anything unparseable is an empty list rather than
        a failed import.
        """
        raw = self.copy_dirs.strip()
        if not raw:
            return []
        try:
            parsed = json.loads(raw)
        except json.JSONDecodeError:
            return [raw]
        if isinstance(parsed, str):
            return [parsed]
        if isinstance(parsed, list):
            return [item for item in parsed if isinstance(item, str) and item.strip()]
        return []

    def to_json(self, path: str | Path) -> None:
        p = Path(path)
        fd = os.open(str(p), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w") as f:
            _ = f.write(json.dumps(self.to_dict(), indent=2) + "\n")

    @classmethod
    def from_dict(cls, data: dict[str, PlanValue]) -> ImportPlan:
        return cls(
            source=_str(data.get("source", "")),
            tenant=_str(data.get("tenant", "")),
            apply=_bool(data.get("apply", False)),
            start=_bool(data.get("start", False)),
            old_stopped=_bool(data.get("old_stopped", False)),
            force=_bool(data.get("force", False)),
            docker_group=_bool(data.get("docker_group", False)),
            with_nanocode=_bool(data.get("with_nanocode", False)),
            with_pebble=_bool(data.get("with_pebble", False)),
            with_opencode=_bool(data.get("with_opencode", False)),
            with_kimi=_bool(data.get("with_kimi", False)),
            with_toolchains=_bool(data.get("with_toolchains", False)),
            with_vision=_bool(data.get("with_vision", False)),
            tensorzero_url=_str(data.get("tensorzero_url", "")),
            llm_model=_str(data.get("llm_model", "")),
            include_archived=_bool(data.get("include_archived", False)),
            copy_dirs=_str(data.get("copy_dirs", "")),
            mem0_api_base=_str(data.get("mem0_api_base", "")),
            database_backend=_str(data.get("database_backend", "")),
        )

    @classmethod
    def from_json(cls, path: str | Path) -> ImportPlan:
        raw = json.loads(Path(path).read_text())
        if not isinstance(raw, dict):
            raise ImportPlanFormatError("import plan JSON must be an object")
        data: dict[str, PlanValue] = {}
        for key, value in raw.items():
            if isinstance(key, str) and isinstance(value, (str, bool)):
                data[key] = value
        return cls.from_dict(data)


def _str(value: object) -> str:
    return value if isinstance(value, str) else ""


def _bool(value: object) -> bool:
    return value if isinstance(value, bool) else False
