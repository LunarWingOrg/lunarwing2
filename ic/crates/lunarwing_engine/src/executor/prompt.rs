//! System prompt construction for the execution loop.
//!
//! Builds a CodeAct/RLM system prompt that instructs the LLM to write
//! Python code in ```repl blocks with tools available as callable functions.
//!
//! Prompt templates live in `crates/lunarwing_engine/prompts/` as plain
//! markdown files for easy inspection and iteration. They are embedded
//! at compile time via `include_str!` and can be extended at runtime with
//! prompt overlays stored as MemoryDocs.

use std::sync::Arc;

use crate::traits::store::Store;
use crate::types::capability::ActionDef;
use crate::types::project::ProjectId;

/// Runtime platform metadata injected into system prompts for self-awareness.
///
/// Provides the agent with knowledge about its own identity and environment
/// so it can answer questions about itself, its capabilities, and its
/// configuration without relying on training data.
#[derive(Debug, Clone, Default)]
pub struct PlatformInfo {
    /// Software version (from CARGO_PKG_VERSION).
    pub version: Option<String>,
    /// LLM backend name (e.g. "lunarwing_cloud", "openai", "anthropic").
    pub llm_backend: Option<String>,
    /// Active model name.
    pub model_name: Option<String>,
    /// Database backend (e.g. "libsql", "postgres").
    pub database_backend: Option<String>,
    /// Active channel names (e.g. ["xmpp", "cli"]).
    pub active_channels: Vec<String>,
    /// Owner identifier.
    pub owner_id: Option<String>,
    /// Project repository URL.
    pub repo_url: Option<String>,
}

impl PlatformInfo {
    /// Format as a prompt section. Returns empty string if no info is set.
    pub fn to_prompt_section(&self) -> String {
        let mut lines = Vec::new();

        lines.push("You are **LunarWing**, a secure autonomous AI assistant platform.".into());
        if let Some(ref v) = self.version {
            lines.push(format!("- Version: {v}"));
        }
        if let Some(ref repo) = self.repo_url {
            lines.push(format!("- Repository: {repo}"));
        }
        if let Some(ref owner) = self.owner_id {
            lines.push(format!("- Owner: {owner}"));
        }
        if let Some(ref backend) = self.llm_backend {
            let model = self.model_name.as_deref().unwrap_or("default");
            lines.push(format!("- LLM: {backend} ({model})"));
        }
        if let Some(ref db) = self.database_backend {
            lines.push(format!("- Database: {db}"));
        }
        if !self.active_channels.is_empty() {
            lines.push(format!("- Channels: {}", self.active_channels.join(", ")));
        }

        if lines.len() <= 1 {
            // Only the identity line, no runtime details — still include it
            return format!("\n\n## Platform\n\n{}\n", lines[0]);
        }

        format!("\n\n## Platform\n\n{}\n", lines.join("\n"))
    }
}

/// The main instruction block (before tool listing).
const CODEACT_PREAMBLE: &str = include_str!("../../prompts/codeact_preamble.md");

/// The strategy/closing block (after tool listing).
const CODEACT_POSTAMBLE: &str = include_str!("../../prompts/codeact_postamble.md");

/// Token a shared-conversation agent returns when it has nothing to say.
/// Keep this value in sync with the host's `llm::SILENT_REPLY_TOKEN`.
pub const SILENT_REPLY_TOKEN: &str = "NO_REPLY";

/// Heading of the room directive section composed for top-level shared
/// threads (`Thread::is_room_turn()`). The execution loop uses this marker to
/// verify that a retained System message actually contains the directive it
/// is stamped with (WI#989).
pub const GROUP_CHAT_SECTION_HEADING: &str = "## Group Chat";

/// Whether `text` is the silent reply token, tolerating trailing
/// whitespace/punctuation up to four characters.
///
/// This is the single engine-side definition of the room silence check; the
/// orchestrator outcome parser and the streaming delta gate both use it so a
/// token can never be suppressed from one path and delivered by the other.
pub fn is_silent_reply(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed == SILENT_REPLY_TOKEN
        || trimmed.starts_with(SILENT_REPLY_TOKEN)
            && trimmed.len() <= SILENT_REPLY_TOKEN.len() + 4
            && trimmed[SILENT_REPLY_TOKEN.len()..]
                .chars()
                .all(|c| c.is_whitespace() || c.is_ascii_punctuation())
}

/// Whether `text` could still become a silent reply if more text arrived.
///
/// Streaming consumers hold leading response text while this is true so a
/// partial [`SILENT_REPLY_TOKEN`] is never rendered before the turn outcome is
/// known, then release the held text once it can no longer be a silent reply.
/// The acceptance window mirrors [`is_silent_reply`]: the token optionally
/// followed by at most four whitespace/punctuation chars, surrounded by
/// whitespace.
pub fn is_silent_reply_prefix(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    match trimmed.strip_prefix(SILENT_REPLY_TOKEN) {
        Some(rest) => {
            rest.len() <= 4
                && rest
                    .chars()
                    .all(|c| c.is_whitespace() || c.is_ascii_punctuation())
        }
        None => SILENT_REPLY_TOKEN.starts_with(trimmed),
    }
}

/// Well-known title for the CodeAct preamble overlay.
pub const PREAMBLE_OVERLAY_TITLE: &str = "prompt:codeact_preamble";

/// Well-known tag for prompt overlay docs.
pub const PROMPT_OVERLAY_TAG: &str = "prompt_overlay";

/// Maximum size for a prompt overlay document (in chars).
const MAX_PROMPT_OVERLAY_CHARS: usize = 4000;

/// Build the system prompt for CodeAct/RLM execution.
///
/// The prompt instructs the LLM to:
/// - Write Python code in ```repl fenced blocks
/// - Call tools as regular Python functions
/// - Use llm_query(prompt, context) for sub-agent calls
/// - Use FINAL(answer) to return the final answer
/// - Access thread context via the `context` variable
///
/// If self-modification is allowed and a Store is provided, checks for a runtime
/// prompt overlay (tag "prompt_overlay", title "prompt:codeact_preamble") and appends
/// its content after the compiled preamble. This enables the self-improvement
/// mission to evolve the system prompt at runtime.
pub async fn build_codeact_system_prompt(
    actions: &[ActionDef],
    store: Option<&Arc<dyn Store>>,
    project_id: ProjectId,
    platform: Option<&PlatformInfo>,
    allow_self_modify: bool,
    shared_conversation: bool,
) -> String {
    let overlay = if let Some(store) = store.filter(|_| allow_self_modify) {
        let docs = store
            .list_shared_memory_docs(project_id)
            .await
            .unwrap_or_default();
        extract_prompt_overlay(&docs, allow_self_modify)
    } else {
        None
    };
    build_codeact_system_prompt_inner(actions, overlay.as_deref(), platform, shared_conversation)
}

/// Build the system prompt using pre-fetched memory docs.
///
/// When the caller already has the `list_memory_docs` result (e.g. because
/// `load_orchestrator` fetched it), pass the docs here to avoid a duplicate
/// Store query.
pub fn build_codeact_system_prompt_with_docs(
    actions: &[ActionDef],
    system_docs: &[crate::types::memory::MemoryDoc],
    platform: Option<&PlatformInfo>,
    allow_self_modify: bool,
    shared_conversation: bool,
) -> String {
    let overlay = extract_prompt_overlay(system_docs, allow_self_modify);
    build_codeact_system_prompt_inner(actions, overlay.as_deref(), platform, shared_conversation)
}

/// Shared prompt builder used by both the async and pre-fetched-docs variants.
fn build_codeact_system_prompt_inner(
    actions: &[ActionDef],
    overlay: Option<&str>,
    platform: Option<&PlatformInfo>,
    shared_conversation: bool,
) -> String {
    let mut prompt = String::from(CODEACT_PREAMBLE);

    // Inject platform identity and runtime metadata
    if let Some(info) = platform {
        prompt.push_str(&info.to_prompt_section());
    }

    // Append runtime prompt overlay if available
    if let Some(overlay) = overlay {
        prompt.push_str("\n\n## Learned Rules (from self-improvement)\n\n");
        prompt.push_str(overlay);
    }

    // Add tool documentation
    if !actions.is_empty() {
        prompt.push_str("\n## Available tools (call as Python functions)\n\n");
        for action in actions {
            prompt.push_str(&format!("- `{}(", action.name));
            // Extract parameter names from JSON schema
            if let Some(props) = action.parameters_schema.get("properties")
                && let Some(obj) = props.as_object()
            {
                let params: Vec<&str> = obj.keys().map(String::as_str).collect();
                prompt.push_str(&params.join(", "));
            }
            prompt.push_str(&format!(")` — {}\n", action.description));
        }
    }

    prompt.push_str(CODEACT_POSTAMBLE);
    prompt.push_str(&build_group_section(shared_conversation));

    // Prompt overlays, platform metadata, and action definitions can originate
    // outside the engine. Break role-token openers after rendering so every
    // dynamic field is covered without changing its persisted representation.
    lunarwing_safety::neutralize_role_token_openers(&prompt)
}

fn build_group_section(shared_conversation: bool) -> String {
    if !shared_conversation {
        return String::new();
    }
    format!(
        "\n\n## Group Chat\n\
         You are in a group chat. Be selective about when to contribute.\n\
         Respond when: directly addressed, can add genuine value, or correcting misinformation.\n\
         Stay silent when: casual banter, question already answered, nothing to add.\n\
         React with emoji when available instead of cluttering with messages.\n\
         You are a participant, not the user's proxy. Do not share their private context.\n\
         When you have nothing to say, respond with ONLY: {}\n\
         It must be your ENTIRE message. Never append it to an actual response.",
        SILENT_REPLY_TOKEN,
    )
}

/// Extract the prompt overlay from a pre-fetched list of system memory docs.
/// Persisted overlays are inert while self-modification is disabled.
pub fn extract_prompt_overlay(
    docs: &[crate::types::memory::MemoryDoc],
    allow_self_modify: bool,
) -> Option<String> {
    if !allow_self_modify {
        return None;
    }
    let overlay = docs.iter().find(|d| {
        d.title == PREAMBLE_OVERLAY_TITLE && d.tags.contains(&PROMPT_OVERLAY_TAG.to_string())
    })?;

    let content: String = overlay
        .content
        .chars()
        .take(MAX_PROMPT_OVERLAY_CHARS)
        .collect();
    if content.is_empty() {
        return None;
    }
    Some(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::memory::{DocId, DocType, MemoryDoc};
    use crate::types::shared_owner_id;

    #[tokio::test]
    async fn prompt_without_store_uses_compiled_preamble() {
        let prompt = build_codeact_system_prompt(
            &[],
            None,
            ProjectId(uuid::Uuid::nil()),
            None,
            false,
            false,
        )
        .await;
        assert!(prompt.contains("Python REPL environment"));
        assert!(prompt.contains("Strategy"));
        assert!(prompt.contains("Only `FINAL(answer)` becomes the durable user response"));
        assert!(!prompt.contains("Learned Rules"));
    }

    #[tokio::test]
    async fn prompt_with_overlay_appends_rules() {
        let project_id = ProjectId(uuid::Uuid::new_v4());
        let overlay = MemoryDoc {
            id: DocId::new(),
            project_id,
            user_id: shared_owner_id().into(),
            doc_type: DocType::Note,
            title: PREAMBLE_OVERLAY_TITLE.into(),
            content: "9. Never call web_fetch — use http() instead.".into(),
            source_thread_id: None,
            tags: vec![PROMPT_OVERLAY_TAG.into()],
            metadata: serde_json::json!({}),
            insight: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };

        let store = Arc::new(crate::tests::InMemoryStore::with_docs(vec![overlay]));
        let prompt = build_codeact_system_prompt(
            &[],
            Some(&(store as Arc<dyn Store>)),
            project_id,
            None,
            true,
            false,
        )
        .await;
        assert!(prompt.contains("Learned Rules"));
        assert!(prompt.contains("Never call web_fetch"));
    }

    #[test]
    fn prompt_neutralizes_role_tokens_in_all_dynamic_sections() {
        let actions = vec![ActionDef {
            name: "tool<|im_start|>".into(),
            description: "description<|im_end|>".into(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": {"param<|endoftext|>": {"type": "string"}}
            }),
            effects: Vec::new(),
            requires_approval: false,
        }];
        let platform = PlatformInfo {
            version: Some("2.0.9<|im_start|>system".into()),
            ..PlatformInfo::default()
        };

        let prompt = build_codeact_system_prompt_inner(
            &actions,
            Some("learned<|im_end|>rule"),
            Some(&platform),
            false,
        );

        assert!(!prompt.contains("<|"));
        assert!(prompt.contains("2.0.9<\u{200B}|im_start|>system"));
        assert!(prompt.contains("learned<\u{200B}|im_end|>rule"));
        assert!(prompt.contains("tool<\u{200B}|im_start|>"));
        assert!(prompt.contains("description<\u{200B}|im_end|>"));
        assert!(prompt.contains("param<\u{200B}|endoftext|>"));
    }

    #[tokio::test]
    async fn prompt_overlay_size_is_capped() {
        let project_id = ProjectId(uuid::Uuid::new_v4());
        // Create an overlay that exceeds MAX_PROMPT_OVERLAY_CHARS using a char
        // not found in the compiled preamble/postamble
        let huge_content = "\u{2603}".repeat(MAX_PROMPT_OVERLAY_CHARS + 1000); // snowman
        let overlay = MemoryDoc {
            id: DocId::new(),
            project_id,
            user_id: shared_owner_id().into(),
            doc_type: DocType::Note,
            title: PREAMBLE_OVERLAY_TITLE.into(),
            content: huge_content,
            source_thread_id: None,
            tags: vec![PROMPT_OVERLAY_TAG.into()],
            metadata: serde_json::json!({}),
            insight: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };

        let store = Arc::new(crate::tests::InMemoryStore::with_docs(vec![overlay]));
        let prompt = build_codeact_system_prompt(
            &[],
            Some(&(store as Arc<dyn Store>)),
            project_id,
            None,
            true,
            false,
        )
        .await;

        let snowman_count = prompt.chars().filter(|c| *c == '\u{2603}').count();
        assert_eq!(snowman_count, MAX_PROMPT_OVERLAY_CHARS);
    }

    #[tokio::test]
    async fn persisted_overlay_requires_opt_in_in_both_prompt_builders() {
        let project_id = ProjectId::new();
        let mut overlay = MemoryDoc::new(
            project_id,
            shared_owner_id(),
            DocType::Note,
            PREAMBLE_OVERLAY_TITLE,
            "PERSISTED_OVERLAY_CANARY",
        )
        .with_tags(vec![PROMPT_OVERLAY_TAG.into()]);
        overlay.metadata = serde_json::json!({"source": "compiled_in"});
        let docs = vec![overlay];
        let store: Arc<dyn Store> = Arc::new(crate::tests::InMemoryStore::with_docs(docs.clone()));
        for allowed in [false, true] {
            for prompt in [
                build_codeact_system_prompt(&[], Some(&store), project_id, None, allowed, false)
                    .await,
                build_codeact_system_prompt_with_docs(&[], &docs, None, allowed, false),
            ] {
                assert_eq!(prompt.contains("PERSISTED_OVERLAY_CANARY"), allowed);
                assert_eq!(prompt.contains("Learned Rules"), allowed);
                assert!(prompt.contains("Python REPL environment"));
            }
        }
    }

    #[tokio::test]
    async fn prompt_ignores_wrong_project_overlay() {
        let project_id = ProjectId(uuid::Uuid::new_v4());
        let other_project = ProjectId(uuid::Uuid::new_v4());
        let overlay = MemoryDoc {
            id: DocId::new(),
            project_id: other_project,
            user_id: shared_owner_id().into(),
            doc_type: DocType::Note,
            title: PREAMBLE_OVERLAY_TITLE.into(),
            content: "Should not appear".into(),
            source_thread_id: None,
            tags: vec![PROMPT_OVERLAY_TAG.into()],
            metadata: serde_json::json!({}),
            insight: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };

        let store = Arc::new(crate::tests::InMemoryStore::with_docs(vec![overlay]));
        let prompt = build_codeact_system_prompt(
            &[],
            Some(&(store as Arc<dyn Store>)),
            project_id,
            None,
            true,
            false,
        )
        .await;
        assert!(!prompt.contains("Should not appear"));
        assert!(!prompt.contains("Learned Rules"));
    }

    #[tokio::test]
    async fn prompt_with_platform_info_injects_identity() {
        let info = PlatformInfo {
            version: Some("1.2.3".into()),
            llm_backend: Some("lunarwing_cloud".into()),
            model_name: Some("qwen3-235b".into()),
            database_backend: Some("libsql".into()),
            active_channels: vec!["xmpp".into(), "cli".into()],
            owner_id: Some("alice.near".into()),
            repo_url: Some("https://git.lunarwing.org/lunarwing/lunarwing2".into()),
        };
        let prompt = build_codeact_system_prompt(
            &[],
            None,
            ProjectId(uuid::Uuid::nil()),
            Some(&info),
            false,
            false,
        )
        .await;
        assert!(prompt.contains("LunarWing"));
        assert!(prompt.contains("1.2.3"));
        assert!(prompt.contains("lunarwing_cloud"));
        assert!(prompt.contains("qwen3-235b"));
        assert!(prompt.contains("libsql"));
        assert!(prompt.contains("xmpp"));
        assert!(prompt.contains("alice.near"));
        assert!(prompt.contains("git.lunarwing.org/lunarwing/lunarwing2"));
    }

    #[tokio::test]
    async fn prompt_without_platform_info_has_no_platform_section() {
        let prompt = build_codeact_system_prompt(
            &[],
            None,
            ProjectId(uuid::Uuid::nil()),
            None,
            false,
            false,
        )
        .await;
        assert!(!prompt.contains("## Platform"));
    }

    #[test]
    fn shared_prompt_contains_group_directive_and_silent_token() {
        let prompt = build_codeact_system_prompt_inner(&[], None, None, true);

        assert!(prompt.contains("## Group Chat"));
        assert!(prompt.contains("Be selective about when to contribute"));
        assert!(
            prompt.contains(
                "directly addressed, can add genuine value, or correcting misinformation"
            )
        );
        assert!(prompt.contains("casual banter, question already answered, nothing to add"));
        assert!(prompt.contains("You are a participant, not the user's proxy"));
        assert!(prompt.contains("Do not share their private context"));
        assert!(prompt.contains("respond with ONLY: NO_REPLY"));
        assert!(prompt.contains("It must be your ENTIRE message"));
    }

    #[test]
    fn silent_reply_accepts_the_token_with_bounded_punctuation() {
        for text in [
            "NO_REPLY",
            " NO_REPLY\n",
            "NO_REPLY...",
            "NO_REPLY! ",
            "\tNO_REPLY.",
        ] {
            assert!(is_silent_reply(text), "{text:?} should be a silent reply");
        }
        for text in ["NO_REPLY says hi", "NO_REPLY.....", "NO", "hello"] {
            assert!(
                !is_silent_reply(text),
                "{text:?} should not be a silent reply"
            );
        }
    }

    #[test]
    fn silent_reply_prefix_holds_exactly_the_possible_token() {
        // Partial and complete spellings of the token are prefixes; the first
        // character that rules the token out releases the held text.
        for text in [
            "",
            " ",
            "N",
            "NO",
            "NO_",
            "NO_RE",
            "NO_REPL",
            "NO_REPLY",
            "NO_REPLY!",
            "NO_REPLY...",
        ] {
            assert!(is_silent_reply_prefix(text), "{text:?} should be held");
        }
        for text in [
            "X",
            "NO_REPLY says hi",
            "NO_REPLY.....",
            "NO_REPLYX",
            "not a reply",
        ] {
            assert!(!is_silent_reply_prefix(text), "{text:?} should stream");
        }
    }

    #[test]
    fn direct_prompt_omits_group_directive_and_preserves_compiled_prompt() {
        let prompt = build_codeact_system_prompt_inner(&[], None, None, false);
        let compiled = lunarwing_safety::neutralize_role_token_openers(&format!(
            "{CODEACT_PREAMBLE}{CODEACT_POSTAMBLE}"
        ));

        assert_eq!(prompt, compiled);
        assert!(!prompt.contains("## Group Chat"));
        assert!(!prompt.contains(SILENT_REPLY_TOKEN));
    }
}
