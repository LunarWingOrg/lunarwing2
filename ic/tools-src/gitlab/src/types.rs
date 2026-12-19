use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum GitlabAction {
    CurrentUser {},
    ListProjects {
        #[serde(default = "default_per_page")]
        per_page: u32,
        #[serde(default = "default_page")]
        page: u32,
        #[serde(default)]
        search: Option<String>,
        #[serde(default = "default_membership")]
        membership: bool,
    },
    GetProject {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
    },
    CreateProject {
        name: String,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        description: Option<String>,
        #[serde(default = "default_visibility")]
        visibility: String,
        #[serde(default = "default_true")]
        initialize_with_readme: bool,
    },
    ListIssues {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        #[serde(default = "default_issue_state")]
        state: String,
        #[serde(default = "default_per_page")]
        per_page: u32,
        #[serde(default = "default_page")]
        page: u32,
        /// Fetch every page in one bounded call; use when the user wants all
        /// matching issues (e.g. "list all work items"). Response pagination
        /// gains `fetched_pages`, `truncated`, and `resume_page` fields.
        #[serde(default)]
        all_pages: bool,
    },
    GetIssue {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        iid: u64,
    },
    /// Retrieve a GitLab Work Item of any type (Issue, Task, Incident, ...).
    GetWorkItem {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        iid: u64,
    },
    /// List GitLab's unified Work Items model, including Issue and Task types.
    ListWorkItems {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        #[serde(default = "default_issue_state")]
        state: String,
        #[serde(default = "default_per_page")]
        per_page: u32,
        /// Opaque keyset cursor returned as `pagination.next_cursor`.
        #[serde(default)]
        cursor: Option<String>,
        /// Fetch every page in one bounded call by following GitLab's keyset
        /// `Link: rel="next"` cursor chain.
        #[serde(default)]
        all_pages: bool,
    },
    CreateIssue {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        title: String,
        /// GitLab's REST field is `description`; `body` is accepted as an
        /// alias because callers habitually reuse the note-action parameter
        /// name (WI#266). Supplying both is rejected in `parse_action`.
        #[serde(alias = "body", default)]
        description: Option<String>,
        #[serde(default)]
        labels: Vec<String>,
        #[serde(default)]
        assignee_ids: Vec<u64>,
    },
    UpdateIssue {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        iid: u64,
        #[serde(default)]
        title: Option<String>,
        #[serde(alias = "body", default)]
        description: Option<String>,
        #[serde(default)]
        state_event: Option<String>,
        #[serde(default)]
        labels: Option<Vec<String>>,
        /// Numeric user IDs to set as assignees. Omitted leaves the current
        /// assignees untouched; an empty array clears them all (WI#1241).
        #[serde(default)]
        assignee_ids: Option<Vec<u64>>,
    },
    ListIssueNotes {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        iid: u64,
        #[serde(default = "default_per_page")]
        per_page: u32,
        #[serde(default = "default_page")]
        page: u32,
    },
    CreateIssueNote {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        iid: u64,
        body: String,
    },
    ListMergeRequests {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        #[serde(default = "default_mr_state")]
        state: String,
        #[serde(default)]
        source_branch: Option<String>,
        #[serde(default)]
        target_branch: Option<String>,
        #[serde(default = "default_per_page")]
        per_page: u32,
        #[serde(default = "default_page")]
        page: u32,
        /// Fetch every matching page in one bounded call for review
        /// inventories; inspect `pagination.complete` before reviewing all.
        #[serde(default)]
        all_pages: bool,
    },
    GetMergeRequest {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        iid: u64,
    },
    /// Get the current MR's file list and per-file diffs directly from
    /// GitLab, without requiring a local checkout.
    GetMrChanges {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        iid: u64,
        /// Request raw diffs from Gitaly; file and response limits still apply.
        #[serde(default)]
        access_raw_diffs: bool,
    },
    CreateMergeRequest {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        source_branch: String,
        target_branch: String,
        title: String,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        remove_source_branch: bool,
        #[serde(default)]
        squash: bool,
    },
    UpdateMergeRequest {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        iid: u64,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        state_event: Option<String>,
        #[serde(default)]
        target_branch: Option<String>,
    },
    ListMrNotes {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        iid: u64,
        #[serde(default = "default_per_page")]
        per_page: u32,
        #[serde(default = "default_page")]
        page: u32,
    },
    CreateMrNote {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        iid: u64,
        body: String,
    },
    ApproveMergeRequest {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        iid: u64,
        sha: String,
    },
    /// Remove only the configured GitLab user's approval from the MR.
    UnapproveMergeRequest {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        iid: u64,
    },
    MergeMergeRequest {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        iid: u64,
        sha: String,
        #[serde(default)]
        merge_commit_message: Option<String>,
        #[serde(default)]
        squash: bool,
        #[serde(default)]
        should_remove_source_branch: bool,
    },
    ListBranches {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        #[serde(default)]
        search: Option<String>,
        #[serde(default = "default_per_page")]
        per_page: u32,
        #[serde(default = "default_page")]
        page: u32,
    },
    GetBranch {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        branch: String,
    },
    CreateBranch {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        branch: String,
        #[serde(rename = "ref")]
        ref_: String,
    },
    DeleteBranch {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        branch: String,
    },
    GetFileContent {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        path: String,
        #[serde(rename = "ref")]
        ref_: String,
        /// First byte of the file to return (default 0). Advance with
        /// `next_start_byte` from a truncated response (WI#1049).
        #[serde(default)]
        start_byte: Option<u64>,
        /// Window size in bytes (default 4096, capped at 32768). Base64
        /// encoding expands 4/3; ask for less to see plain text guaranteed.
        #[serde(default)]
        max_bytes: Option<u64>,
    },
    CreateOrUpdateFile {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        path: String,
        branch: String,
        content: String,
        commit_message: String,
        #[serde(default)]
        encoding: Option<String>,
        #[serde(default)]
        author_email: Option<String>,
        #[serde(default)]
        author_name: Option<String>,
        #[serde(default)]
        last_commit_id: Option<String>,
    },
    DeleteFile {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        path: String,
        branch: String,
        commit_message: String,
        last_commit_id: String,
    },
    /// Hits are returned as a compact summary (id/name/path_with_namespace/
    /// visibility/web_url). Pages are capped at 20 hits; use
    /// `pagination.next_page` to continue.
    SearchProjects {
        query: String,
        #[serde(default = "default_per_page")]
        per_page: u32,
        #[serde(default = "default_page")]
        page: u32,
    },
    /// Hits are returned as a compact triage summary (id/iid/title/state/
    /// labels/author and assignees as usernames/confidential/created_at/
    /// updated_at/closed_at/web_url); `description`, `milestone` and the other
    /// nested objects are dropped, so fetch the full item by iid or web_url.
    /// Pages are capped at 20 hits so a broad term cannot exhaust the guest
    /// sandbox; use `pagination.next_page` to continue.
    SearchIssues {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        query: String,
        #[serde(default = "default_per_page")]
        per_page: u32,
        #[serde(default = "default_page")]
        page: u32,
    },
    /// Hits are returned as a compact summary (path/filename/ref/startline)
    /// plus the matched snippet `data`, cut to 2,000 characters per hit
    /// (`data_truncated: true` marks a cut snippet). Pages are capped at 20
    /// hits; use `pagination.next_page` to continue.
    SearchBlobs {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        query: String,
        /// Branch or tag to search, passed to GitLab's project search `ref`
        /// filter. GitLab searches the project's default branch when this is
        /// omitted, so a file that exists only on a feature branch is
        /// invisible without it (WI#315).
        #[serde(rename = "ref", default)]
        ref_: Option<String>,
        #[serde(default = "default_per_page")]
        per_page: u32,
        #[serde(default = "default_page")]
        page: u32,
    },
    ListPipelines {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        #[serde(default)]
        status: Option<String>,
        #[serde(rename = "ref", default)]
        ref_: Option<String>,
        #[serde(default = "default_per_page")]
        per_page: u32,
        #[serde(default = "default_page")]
        page: u32,
    },
    GetPipeline {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        pipeline_id: u64,
    },
    ListJobs {
        #[serde(alias = "project_id", deserialize_with = "deserialize_project")]
        project: String,
        pipeline_id: u64,
        #[serde(default = "default_per_page")]
        per_page: u32,
        #[serde(default = "default_page")]
        page: u32,
    },
}

fn default_per_page() -> u32 {
    20
}

fn default_page() -> u32 {
    1
}

fn default_membership() -> bool {
    true
}

fn default_visibility() -> String {
    "private".to_string()
}

fn default_issue_state() -> String {
    "opened".to_string()
}

fn default_mr_state() -> String {
    "opened".to_string()
}

fn default_true() -> bool {
    true
}

/// Accept a GitLab project reference as either a numeric ID (`35`) or a
/// string (`"35"` / `"group/project"`). LLM callers routinely emit the
/// numeric JSON form for integer IDs; rejecting it only forces a retry.
/// Also reachable via the `project_id` alias, matching GitLab API naming.
fn deserialize_project<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, Visitor};

    struct ProjectVisitor;

    impl Visitor<'_> for ProjectVisitor {
        type Value = String;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a project ID (integer) or path (string)")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<String, E> {
            Ok(value.to_string())
        }

        fn visit_u64<E: de::Error>(self, value: u64) -> Result<String, E> {
            Ok(value.to_string())
        }

        fn visit_i64<E: de::Error>(self, value: i64) -> Result<String, E> {
            u64::try_from(value)
                .map(|id| id.to_string())
                .map_err(|_| E::custom("project ID must not be negative"))
        }
    }

    deserializer.deserialize_any(ProjectVisitor)
}
