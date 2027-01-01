"""Data model for the Hermes -> LunarWing import.

Two layers:

* **Source IR** (``HermesAgentSnapshot`` and friends) — a neutral, in-memory
  representation of what ``extract.py`` reads off disk from a Hermes agent.
* **Mapped rows** (``MappedAgent`` and friends) — owner-agnostic LunarWing row
  objects produced by ``mapper.py``. ``user_id`` (the owner scope) is
  intentionally NOT baked in here: it is only known after a tenant is
  provisioned, so ``loader.py`` binds it at insert time.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime
from typing import Any

from hermes_kawarimi.kanban import HermesKanbanBoard
from hermes_kawarimi.leftovers_scan import LeftoverInventory
from hermes_kawarimi.memory_providers import ProviderStore

# Why a collected skill file carries no text. The extractor records a file it
# could not read as content="" — the same value a genuinely empty file has —
# so the reason travels with the row instead of being inferred from the text.
SKILL_FILE_OVERSIZED = "oversized"
SKILL_FILE_UNREADABLE = "unreadable"
SKILL_FILE_EMPTY = "empty"
SKILL_FILE_SKIPPED_REASONS = (
    SKILL_FILE_OVERSIZED,
    SKILL_FILE_UNREADABLE,
    SKILL_FILE_EMPTY,
)

# --------------------------------------------------------------------------- #
# Source IR — mirrors the Hermes on-disk footprint
# --------------------------------------------------------------------------- #


@dataclass
class HermesMessage:
    """One row of Hermes ``state.db`` ``messages``."""

    id: int
    role: str
    content: str | None
    timestamp: float
    tool_calls: str | None = None
    tool_name: str | None = None
    # Optional per-result call id (present on Hermes homes that record it);
    # ``None`` means the result is matched positionally/by tool name instead.
    tool_call_id: str | None = None


@dataclass
class HermesSession:
    """One row of Hermes ``state.db`` ``sessions`` plus its messages."""

    id: str
    source: str
    started_at: float
    user_id: str | None = None
    chat_id: str | None = None
    thread_id: str | None = None
    title: str | None = None
    model: str | None = None
    profile_name: str | None = None
    ended_at: float | None = None
    archived: bool = False
    messages: list[HermesMessage] = field(default_factory=list)


@dataclass
class HermesSkillFile:
    """One file inside a skill directory (``SKILL.md`` or a sidecar)."""

    # Path relative to the skill's own directory, e.g. "SKILL.md",
    # "scripts/run.py", "references/api.md".
    rel_path: str
    content: str
    # Byte size, kept so the report can flag large sidecars without re-reading.
    size: int = 0
    # Why ``content`` is empty when it is: "" for a readable text file, or one
    # of SKILL_FILE_SKIPPED_REASONS. An empty file and an unreadable binary are
    # both "no text", and the import must be able to say which one it was.
    skipped_reason: str = ""


@dataclass
class HermesSkill:
    """One Hermes skill directory, read verbatim from disk.

    No translation happens here — this is the source IR. ``frontmatter`` holds
    the parsed YAML mapping (or ``None`` when the file has no frontmatter);
    ``raw`` holds the whole file text so the mapper can preserve anything the
    parser did not model.
    """

    # Directory name on disk (the identity LunarWing would use if flattened).
    dir_name: str
    # Path relative to the Hermes skills root, e.g. "creative/volta-rp-ideas".
    source_rel: str
    # Parsed YAML frontmatter mapping, or None if absent/unparseable.
    frontmatter: dict[str, Any] | None = None
    # Markdown body after the frontmatter (empty when there is no frontmatter).
    body: str = ""
    # Whole-file text of SKILL.md, exactly as on disk.
    raw: str = ""
    # Every file in the skill dir.
    files: list[HermesSkillFile] = field(default_factory=list)
    # Problems found while reading this skill (surfaced in the report).
    warnings: list[str] = field(default_factory=list)

    @property
    def has_scripts(self) -> bool:
        return any(f.rel_path.startswith("scripts/") for f in self.files)

    @property
    def sidecar_count(self) -> int:
        return sum(1 for f in self.files if f.rel_path != "SKILL.md")


@dataclass
class HermesAgentSnapshot:
    """Everything ``extract.py`` reads from a single Hermes agent home."""

    source_path: str
    # Relative path (as it will land in the LunarWing workspace) -> markdown text.
    # e.g. {"SOUL.md": "...", "MEMORY.md": "...", "memories/notes.md": "..."}
    markdown_docs: dict[str, str] = field(default_factory=dict)
    sessions: list[HermesSession] = field(default_factory=list)
    config: dict[str, Any] = field(default_factory=dict)  # parsed config.yaml
    env: dict[str, str] = field(default_factory=dict)  # parsed .env
    auth: dict[str, Any] = field(default_factory=dict)  # parsed auth.json
    # Skills discovered under <home>/skills/ (read-only source IR).
    skills: list[HermesSkill] = field(default_factory=list)
    # Memory-provider stores (Mem0 / Enfold) read from the home.
    memory_providers: list[ProviderStore] = field(default_factory=list)
    # The agent's kanban board (``kanban.db``), or None when it has none.
    kanban: HermesKanbanBoard | None = None
    # Inventory for manual review, independent of any --copy-dir plan.
    leftovers: LeftoverInventory | None = None
    # Non-fatal problems encountered while reading (surfaced in reports).
    warnings: list[str] = field(default_factory=list)

    @property
    def provider_fact_count(self) -> int:
        return sum(store.count for store in self.memory_providers)

    @property
    def message_count(self) -> int:
        return sum(len(s.messages) for s in self.sessions)


# --------------------------------------------------------------------------- #
# Mapped rows — owner-agnostic LunarWing targets
# --------------------------------------------------------------------------- #


@dataclass
class MappedMemoryDoc:
    """A row for ``memory_documents`` (``user_id``/``agent_id`` bound at load)."""

    path: str
    content: str
    metadata: dict[str, Any] = field(default_factory=dict)


@dataclass
class MappedMessage:
    """A row for ``conversation_messages``."""

    id: str  # UUID
    conversation_id: str  # UUID
    role: str
    content: str
    created_at: datetime


@dataclass
class MappedConversation:
    """A row for ``conversations`` plus its messages."""

    id: str  # UUID
    channel: str
    thread_id: str | None
    started_at: datetime
    last_activity: datetime
    metadata: dict[str, Any] = field(default_factory=dict)
    messages: list[MappedMessage] = field(default_factory=list)
    # Source ids to delete on re-import: folded results and obsolete raw
    # assistant call rows without usable calls or prose. Never orphan results.
    retired_message_ids: list[int] = field(default_factory=list)


@dataclass
class MappedJobEvent:
    """A row for ``job_events`` (the audit trail hanging off one job)."""

    id: int  # source row id (0 when the source row had none)
    event_type: str
    data: dict[str, Any]
    created_at: datetime | None = None


@dataclass
class MappedJob:
    """A row for ``agent_jobs``.

    ``source`` is always ``"hermes"``: the runtime lists ``source='direct'``
    jobs as live agent work and ``source='sandbox'`` jobs as sandbox work, so
    an imported board must be neither. A ``direct`` row would put a card with
    no scheduler runtime behind a live job id — a cancellation would fail with
    "no active scheduler runtime" and a restart would try to dispatch a worker
    for work that was never LunarWing's. Imported cards are history: visible to
    ``get_job`` (the detail view) and to job analytics, inert to the scheduler.
    """

    id: str  # UUID
    title: str
    description: str
    status: str
    source: str = "hermes"
    category: str | None = None
    job_mode: str = "worker"
    estimated_time_secs: int | None = None
    repair_attempts: int = 0
    success: bool | None = None
    failure_reason: str | None = None
    created_at: datetime = field(default_factory=lambda: datetime.min)
    started_at: datetime | None = None
    completed_at: datetime | None = None
    events: list[MappedJobEvent] = field(default_factory=list)


@dataclass
class MappedSecret:
    """A secret to encrypt into the ``secrets`` table via ``secrets_ops``."""

    name: str
    value: str
    provider: str | None = None


@dataclass
class MappedSetting:
    """A row for ``settings`` (``value`` serialized to JSONB at load)."""

    key: str
    value: Any


@dataclass
class MappedSkill:
    """A LunarWing skill, ready to write as ``skills/<name>/SKILL.md``.

    LunarWing discovers skills with a single-level ``read_dir``: a directory is
    a skill only when ``SKILL.md`` sits directly inside it. Hermes nests skills
    under category dirs (``creative/volta-rp-ideas/SKILL.md``), so the importer
    flattens to ``skills/<name>/`` and drops the category level.
    """

    # Validated skill name (LunarWing regex) — also the target directory name.
    name: str
    # The original Hermes path, e.g. "creative/volta-rp-ideas" (for the report).
    source_rel: str
    # Rendered SKILL.md: translated frontmatter + original body.
    skill_md: str
    # Sidecar files keyed by path relative to the skill dir (scripts/... etc).
    sidecars: dict[str, str] = field(default_factory=dict)
    # Sidecars the write path cannot carry, mapped to why (empty, unreadable,
    # oversized). Kept so the report and the installed-file check can name the
    # files an installed skill is missing instead of only the ones it has.
    skipped_sidecars: dict[str, str] = field(default_factory=dict)
    # Translated activation keywords, kept for reporting/verification.
    keywords: list[str] = field(default_factory=list)
    # Notes about lossy translation (dropped keys, synthesized keywords, ...).
    warnings: list[str] = field(default_factory=list)
    # The ORIGINAL Hermes frontmatter, verbatim. The installer's fidelity check
    # compares the installed file against this rather than against the mapped
    # text it just wrote, which would only prove the write round-tripped.
    source_frontmatter: dict[str, Any] | None = None

    @property
    def sidecar_count(self) -> int:
        return len(self.sidecars)


@dataclass
class MappedAgent:
    """The full owner-agnostic mapping produced by ``mapper.py``."""

    memory_docs: list[MappedMemoryDoc] = field(default_factory=list)
    conversations: list[MappedConversation] = field(default_factory=list)
    jobs: list[MappedJob] = field(default_factory=list)
    secrets: list[MappedSecret] = field(default_factory=list)
    settings: list[MappedSetting] = field(default_factory=list)
    skills: list[MappedSkill] = field(default_factory=list)
    # What the source home holds that this import does not carry. Carried
    # through unchanged so every preview can report the same gaps.
    leftovers: LeftoverInventory | None = None
    # Per-provider fact counts, for the report ("mem0": 7062, ...).
    provider_facts: dict[str, int] = field(default_factory=dict)
    warnings: list[str] = field(default_factory=list)

    @property
    def message_count(self) -> int:
        return sum(len(c.messages) for c in self.conversations)

    @property
    def job_event_count(self) -> int:
        return sum(len(job.events) for job in self.jobs)

    def counts(self) -> dict[str, int]:
        """Summary counts for the dry-run/inspect report."""
        return {
            "memory_docs": len(self.memory_docs),
            "conversations": len(self.conversations),
            "messages": self.message_count,
            "jobs": len(self.jobs),
            "job_events": self.job_event_count,
            "secrets": len(self.secrets),
            "settings": len(self.settings),
            "skills": len(self.skills),
            "provider_facts": sum(self.provider_facts.values()),
        }
