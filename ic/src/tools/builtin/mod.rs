//! Built-in tools that come with the agent.

pub(crate) mod attachment_store;
mod echo;
pub mod extension_tools;
mod file;
mod http;
pub(crate) mod job;
mod json;
pub mod knowledge;
pub mod memory;
mod message;
pub mod path_utils;
mod restart;
pub mod routine;
pub mod secrets_tools;
pub(crate) mod shell;
pub mod skill_tools;
mod ssh;
mod ssh_git;
mod time;
mod tool_info;

pub use attachment_store::AttachmentStoreTool;
pub use echo::EchoTool;
pub use extension_tools::{
    ExtensionInfoTool, ToolActivateTool, ToolAuthTool, ToolDeactivateTool, ToolInstallTool,
    ToolListTool, ToolRemoveTool, ToolSearchTool, ToolUpdateTool, ToolUpgradeTool,
};
pub use file::{ApplyPatchTool, ListDirTool, ReadFileTool, WriteFileTool};
pub use http::{HttpTool, extract_host_from_params};
pub use job::{
    CancelJobTool, CreateJobTool, CronMissionTool, JobEventsTool, JobPromptTool, JobStatusTool,
    ListJobsTool, PromptQueue, SchedulerSlot,
};
pub use json::JsonTool;
pub use knowledge::{
    KnowledgeGetTopicTool, KnowledgeListStaleTool, KnowledgeListTopicsTool, KnowledgeSearchTool,
    KnowledgeStatsTool, KnowledgeSubmitNoteTool, KnowledgeUpdateStatusTool,
};
pub use memory::{MemoryReadTool, MemorySearchTool, MemoryTreeTool, MemoryWriteTool};
pub use message::MessageTool;
pub use restart::RestartTool;
pub use routine::{
    EventEmitTool, RoutineCreateTool, RoutineDeleteTool, RoutineFireTool, RoutineHistoryTool,
    RoutineListTool, RoutineUpdateTool,
};
pub use secrets_tools::{SecretDeleteTool, SecretListTool};
pub use shell::ShellTool;
pub use skill_tools::{SkillInstallTool, SkillListTool, SkillRemoveTool, SkillSearchTool};
pub use ssh::SshTool;
pub use ssh_git::{SshGitTool, git_ssh_command_for_test};
pub use time::TimeTool;
pub use tool_info::ToolInfoTool;
pub(crate) use tool_info::{engine_action_info, requested_tool_name};
mod html_converter;
pub mod image_analyze;
pub mod image_edit;
pub mod image_gen;

pub use html_converter::convert_html_to_markdown;
pub use image_analyze::ImageAnalyzeTool;
pub use image_edit::ImageEditTool;
pub use image_gen::ImageGenerateTool;

/// Detect image media type from file extension via `mime_guess`.
/// Falls back to `image/jpeg` for unrecognized or non-image extensions.
pub(crate) fn media_type_from_path(path: &str) -> String {
    mime_guess::from_path(path)
        .first_raw()
        .filter(|m| m.starts_with("image/"))
        .unwrap_or("image/jpeg")
        .to_string()
}

/// Build an API URL from a configured base URL and an unversioned path.
///
/// Configured bases come in two shapes: bare (`https://api.example.com`) and
/// already versioned (`https://api.example.com/v1`, or a proxy such as
/// `http://127.0.0.1:3000/openai/v1`). Appending `/v1/<path>` unconditionally
/// turns a versioned base into `/v1/v1/<path>` and the endpoint returns 404,
/// so the segment is only added when the base does not already end in a
/// version segment (`v<digits>`, optionally `alpha`/`beta`).
pub(crate) fn versioned_api_url(base_url: &str, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let path = path.trim_start_matches('/');

    if is_version_segment(base.rsplit('/').next().unwrap_or_default()) {
        format!("{base}/{path}")
    } else {
        format!("{base}/v1/{path}")
    }
}

/// True when `segment` is a version token such as `v1`, `v2`, `v1beta`.
fn is_version_segment(segment: &str) -> bool {
    let Some(mut rest) = segment.strip_prefix('v') else {
        return false;
    };
    for suffix in ["alpha", "beta"] {
        if let Some(stripped) = rest.strip_suffix(suffix) {
            rest = stripped;
            break;
        }
    }
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::versioned_api_url;

    #[test]
    fn versioned_url_appends_v1_to_bare_base() {
        assert_eq!(
            versioned_api_url("https://api.example.com", "chat/completions"),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            versioned_api_url("https://api.example.com/", "/chat/completions"),
            "https://api.example.com/v1/chat/completions"
        );
    }

    #[test]
    fn versioned_url_does_not_double_v1() {
        assert_eq!(
            versioned_api_url("https://api.example.com/v1", "chat/completions"),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            versioned_api_url("http://127.0.0.1:3000/openai/v1", "chat/completions"),
            "http://127.0.0.1:3000/openai/v1/chat/completions"
        );
        assert_eq!(
            versioned_api_url("https://api.example.com/v1/", "images/generations"),
            "https://api.example.com/v1/images/generations"
        );
    }

    #[test]
    fn versioned_url_recognizes_other_version_segments() {
        assert_eq!(
            versioned_api_url("https://api.example.com/v2", "images/edits"),
            "https://api.example.com/v2/images/edits"
        );
        assert_eq!(
            versioned_api_url("https://api.example.com/v1beta", "chat/completions"),
            "https://api.example.com/v1beta/chat/completions"
        );
    }

    #[test]
    fn versioned_url_ignores_hosts_that_look_like_versions() {
        assert_eq!(
            versioned_api_url("https://v1.example.com", "chat/completions"),
            "https://v1.example.com/v1/chat/completions"
        );
    }
}
