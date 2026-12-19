# Self-hosted GitLab WASM Tool

Sandboxed LunarWing tool for GitLab REST API v4. Ported from NearAI IronHub's
GitLab tool, adapted for LunarWing WIT 0.3, self-hosted base URLs, host-side PAT
injection, bounded errors, and approval gating.

## Supported Actions

- Projects: `list_projects`, `get_project`, `create_project`
- Issues: `list_issues`, `get_issue`, `create_issue`, `update_issue`,
  `list_issue_notes`, `create_issue_note`
- Unified Work Items: `list_work_items`, `get_work_item` (Issues, Tasks, and
  hierarchy; `get_issue` automatically falls back when the classic endpoint 404s)
- Merge requests: `list_merge_requests`, `get_merge_request`, `get_mr_changes`,
  `create_merge_request`, `update_merge_request`, `list_mr_notes`,
  `create_mr_note`, `approve_merge_request`, `unapprove_merge_request`,
  `merge_merge_request`
- Branches: `list_branches`, `get_branch`, `create_branch`, `delete_branch`
- Files: `get_file_content`, `create_or_update_file`, `delete_file`
- Search: `search_projects`, `search_issues`, `search_blobs`
- CI/CD: `list_pipelines`, `get_pipeline`, `list_jobs`
- Profile: `current_user`

`project` accepts a numeric project ID or `group/project`, as a JSON string or
number, and may also be spelled `project_id`. Issue, Work Item, and merge
request `iid` values are project-local IDs shown by GitLab, not global IDs.
`list_projects` filters by `search`, not `query`. `list_issues`,
`list_work_items`, and `list_merge_requests` accept `all_pages`; the other list
actions return one page and paginate with `page`/`per_page`.

### Bounded file reads (WI#1049)

`get_file_content` returns a bounded byte window of one file, never the whole
file. It reads the file's metadata with a `HEAD` first, so an oversized file
is refused from size alone instead of being fetched and trapping the WASM
guest. It accepts only `project`, `path`, `ref`, optional `start_byte`
(default 0), and optional `max_bytes` (default 4096, capped at 32768), and
returns:

```json
{"file_path":"src/lib.rs","file_name":"lib.rs","ref":"main","size":91230,
 "encoding":"text","start_byte":0,"end_byte":4096,"max_bytes":4096,
 "truncated":true,"next_start_byte":4096,"last_commit_id":"…","content":"…"}
```

`content` is plain text when the window is valid UTF-8 (a char boundary that
splits a multi-byte character falls back to base64 for that window), and
base64 otherwise (`encoding` says which). When `truncated` is true, pass
`next_start_byte` as `start_byte` for the next window; a `start_byte` at or
past the file size is a controlled error naming the size. `last_commit_id`
still supports the update/delete guards below.

Windows are bytes, not lines, so a continuation can begin mid-line. Because
Engine v2 caps an action result at 8,000 characters, a base64 window larger
than ~5.8 KB is cut in the transcript; keep `max_bytes` at or below 4096 when
you need guaranteed-intact text and page with `next_start_byte`. Above 4 MiB
the read fails with a size-labeled error. `search_blobs` remains the targeted
fallback for a symbol in a huge file: it returns line snippets, which the
windowed read (`start_byte` only) cannot.

### Parameters and branch-scoped search

`search_blobs` accepts an optional `ref` (branch, tag, or commit SHA) passed
to GitLab's project search `ref` filter, for example:

```json
{"action":"search_blobs","project":"lunarwing/lunarwing2","query":"search_blobs","ref":"sweetiebot/kimi-36-20261025-0005"}
```

**Without `ref`, GitLab searches only the project's default branch.** A file
that exists solely on a feature branch is invisible to such a call; empty
results do not mean the file or symbol is absent from the repository. Pass
`ref` whenever searching work in progress on a branch or tag. GitLab
supports `ref` for the repository search scopes (`blobs`, `commits`,
`wiki_blobs`), so `search_issues` and `search_projects` have no `ref`.

### Hit `id` shape

GitLab does not type a search hit's `id` consistently across scopes. Issue,
merge-request, and project hits carry a numeric global ID. Blob hits on an
instance with advanced/exact code search carry the **git blob SHA** — a
40-hex-character string — instead, and some versions send it as `blob_id`
alongside `group_id`. All three are carried through: a numeric `id` stays an
integer, a blob SHA `id` stays the string it is, and `blob_id`/`group_id` are
kept rather than dropped. A blob hit's SHA is useful for follow-up reads.

A single string-`id` hit used to make `serde` reject the **whole page**
(`GitLab returned an unexpected shape: invalid type: string "<sha>", expected
u64`) because the typed page path deserializes the entire array in one call.
If you are debugging a shape error like that, note that serde's reported
column lands on the closing brace of the offending hit object, not on the
offending token.

Invalid parameter names are rejected with the action's exact parameter set
and a rename hint rather than a bare schema violation, for example
`branch not valid for get_file_content; use ref. Valid: [project, path, ref, start_byte, max_bytes]`
and `query not valid for list_projects; use search. Valid: [per_page, page,
search, membership]`. Every offending name in a call is reported at once, so
a single retry can fix all of them. Close misspellings get a
`did you mean <param>?` suggestion and an unknown action name lists the
valid actions. Missing required fields, wrong JSON types, and invalid enum
values are still reported by serde's schema errors; because those errors do
not name the offending field, they are followed by
`Valid for this action: [...]` with the same parameter list.

`create_issue` and `update_issue` accept the issue text as `description`
(GitLab's REST field name) or `body` (the note-action spelling callers
habitually reuse); supplying both in one call is rejected. Note actions
(`create_issue_note`, `create_mr_note`) keep `body` as their only field name
for the note text itself.

`update_issue` also accepts `assignee_ids` (WI#1241), so an existing issue
can be assigned, reassigned, or unassigned without posting a `/assign`
quick-action note. The three states are distinct: a list of numeric user IDs
sets the assignees, an empty array clears them all, and omitting the field
leaves the current assignees untouched. `create_issue` takes the same
numeric IDs.

## Authentication

Create a personal access token with `api` scope, then configure extension through
LunarWing setup UI or CLI. Secret name is `gitlab_token`. LunarWing injects token
as `PRIVATE-TOKEN` only at HTTP boundary; WASM guest can only check whether secret
exists.

Bundled capability file grants only:

```text
https://git.lunarwing.org/api/v4/
```

No wildcard host grant exists. Calls require approval by default; you may
choose "always allow" at the prompt, per-session, or via global auto-approval
config to skip subsequent prompts.

Merge approval and merge actions require current merge-request HEAD `sha`.
Existing-file updates and deletes require current `last_commit_id`; obtain it
from the `last_commit_id` field of a **whole-file** `get_file_content` read
(windowed reads also return it, but a whole-file read costs one JSON response
and is the short path when the file is small). Guards prevent acting on code
changed since review.
List and search responses include GitLab pagination headers in a `pagination`
object beside `items` when those headers are present; blank boundary values
(GitLab sends an empty `x-next-page` on the last page) are omitted.

`list_issues` accepts `all_pages: true` to walk every classic Issues API page
in one bounded call. Pages are fetched at `per_page=100` and merged; the run
stops at 20 pages, 2000 unique items, or 3 MiB of source JSON, whichever comes
first. The merged `pagination` object reports `fetched_pages`, `returned_items`,
`complete`, and `truncated`; when truncated it also carries `resume_page`, which
can be passed as `page` to a normal paged `list_issues` call.

`list_merge_requests` takes the same `all_pages` walk and adds
`source_branch`/`target_branch` filters, so a review loop can inventory one
integration lane without paging or client-side filtering. Branch values are
overloaded by GitLab as refs, so they are validated as nonempty and
percent-encoded.

### Merge request review without a checkout

`get_mr_changes` calls GitLab's `GET /projects/:id/merge_requests/:iid/changes`
and returns the merge request with its `changes` array of per-file diffs
(`old_path`, `new_path`, `diff`, and the `new_file`/`renamed_file`/
`deleted_file` flags). This is the review path for hosts where the repository
cannot be checked out or where the file list is not known in advance; without
it, reviewing means guessing paths for `get_file_content`.

A `changes` array is not automatically the whole diff. The tool adds
`diff_complete`: it is true only when `overflow` is false, an exact
`changes_count` matches the array length, and each entry has nonempty patch
text with no `collapsed` or `too_large` marker set. A count ending in `+`
(for example, `"404+"`) is capped even if `overflow` is false. When
`diff_complete` is false, do not report the review as complete. Use
`get_file_content` at the diff refs for known files whose patches are missing;
use a local checkout to enumerate changes if the file list is capped.

Set `access_raw_diffs: true` to request patches from Gitaly instead of the
database. This can recover collapsed patches but is slower and cannot guarantee
an uncapped file list. GitLab's backend limits and the tool's 8 MiB HTTP response
limit still apply. The `/changes` endpoint is deprecated in GitLab API v4 and
scheduled for removal in v5.

`unapprove_merge_request` removes only the configured
token user's approval (`POST …/unapprove`) and needs no `sha`; it does not
reset other reviewers' approvals.

`list_jobs` returns a **flat** per-job surface rather than GitLab's full job
object (which nests heavy `pipeline`, `commit`, `runner`, `user`, and
`artifacts` sub-objects). Each job carries `id`, `name`, `stage`, `status`,
`failure_reason`, `ref`, `tag`, `allow_failure`, `started_at`, `finished_at`,
`duration`, `queued_duration`, `web_url`, and `created_at`; anything else is one
`web_url` hop away. The response is deserialized straight into that typed shape
(unknown fields are skipped, not materialized), avoiding a full parsed job
tree alongside the raw response. `per_page` is clamped to 50 for this action
to reduce the typical page footprint, but the host call still buffers the
entire response body before parsing. This is a job-count cap, not a byte limit
or a measured guarantee that every response fits the sandboxed guest's memory
ceiling. The reported 2.1.5.0 trap remains unreproduced on this tree; excessive
memory use is a candidate cause, not a confirmed diagnosis. The `pagination`
object is preserved. A missing or null job `id` is returned as `null` rather
than rejecting the entire page; available triage fields and job order remain
intact.

Use `list_work_items` when Tasks and other Work Item types must be included.
GitLab Work Items use opaque keyset cursors rather than page numbers. A normal
call reports `has_next`, `complete`, `returned_items`, and (when present)
`next_cursor`; pass that cursor back as `cursor`. `all_pages: true` follows the
same-origin `Link: rel="next"` chain within one approval and applies the same
20-page / 2000-item / 3-MiB bounds. It preserves first-seen order and removes
duplicate stable Work Item IDs. GitLab keyset pages do not expose a server total;
once the complete chain is exhausted the tool reports the exact unique returned
count as `total`. Truncated or cycle-detected traversals omit `total` rather than
inventing one.

`get_work_item` retrieves Issue or Task details via the collection's exact
`iids` filter. This intentionally avoids GitLab 19.2 instances that expose Work
Items listing but feature-gate the single-item REST endpoint. `get_issue` keeps
the richer classic Issue response and falls back to the same Work Items lookup
only when the classic endpoint returns 404.

Choosing `always` at an approval prompt persists the preference even if that
specific external API request fails (for example, a 404 or transient outage),
so it no longer behaves like one-time `yes`. SSH remains stricter and only
earns persistence after a successful command.

## Another Self-hosted Host

Static WASM capabilities cannot be parameterized from setup fields. Supporting
another host therefore requires explicit deployment-specific grant:

1. Copy tool source and capability file.
2. Replace `git.lunarwing.org` in both `http.allowlist[].host` and credential
   `host_patterns` with exact GitLab hostname. Never use `*`.
3. Update `auth.setup_url`.
4. Write operator-managed workspace config:

   ```json
   {
     "base_url": "https://gitlab.example.com"
   }
   ```

   Save as `config/gitlab.json`.

5. Rebuild and install resulting WASM plus edited sidecar.

Relative URL installs are supported, for example
`https://example.com/gitlab`; corresponding allowlist path must then be
`/gitlab/api/v4/`. HTTP is rejected. Credentials, query strings, and fragments
in `base_url` are rejected. Private-network hosts also require LunarWing's
explicit `ALLOW_PRIVATE_IPS=1` host policy; prefer a narrow HTTPS gateway rather
than globally relaxing egress. Non-443 ports are rejected because capability
and credential grants are hostname-scoped.

## Build

From `ic/`:

```bash
taskset -c 0-11 cargo test -j12 --manifest-path tools-src/gitlab/Cargo.toml
taskset -c 0-11 cargo build --release -j12 --target wasm32-wasip2 \
  --manifest-path tools-src/gitlab/Cargo.toml
```

Artifact:

```text
tools-src/gitlab/target/wasm32-wasip2/release/gitlab_tool.wasm
```
