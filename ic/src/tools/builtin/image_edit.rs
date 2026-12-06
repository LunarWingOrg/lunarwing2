//! Image editing tool using cloud API.

use std::path::PathBuf;

use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};

use crate::context::JobContext;
use crate::tools::builtin::path_utils::read_file_within_base;
use crate::tools::tool::{Tool, ToolError, ToolOutput};

/// Maximum bytes of a source image accepted for upload (20 MiB).
///
/// Bounds both the in-memory read and the multipart body sent to the provider.
/// Below `http`'s 50 MB `save_to` cap and large enough for typical
/// high-resolution PNG/JPEG sources.
const MAX_IMAGE_SOURCE_BYTES: u64 = 20 * 1024 * 1024;

/// Tool for editing images using an AI image editing API.
pub struct ImageEditTool {
    /// API base URL.
    api_base_url: String,
    /// Bearer token for API auth.
    api_key: SecretString,
    /// Model to use.
    model: String,
    /// HTTP client.
    client: reqwest::Client,
    /// Optional base directory for resolving relative image paths.
    base_dir: Option<PathBuf>,
}

impl ImageEditTool {
    /// Create a new image edit tool.
    pub fn new(
        api_base_url: String,
        api_key: String,
        model: String,
        base_dir: Option<PathBuf>,
    ) -> Self {
        let client = crate::net::tls_kex::observed_client_builder()
            .timeout(std::time::Duration::from_secs(180))
            .build()
            .unwrap_or_default();
        Self {
            api_base_url,
            api_key: SecretString::from(api_key),
            model,
            client,
            base_dir,
        }
    }

    /// Read source image bytes from the filesystem.
    ///
    /// The path must resolve under the configured base directory; an absolute
    /// path outside it, a relative escape, and encoded traversal are refused
    /// (WI#1005). A tool built without a base directory fails closed. The file
    /// must be a regular file of at most [`MAX_IMAGE_SOURCE_BYTES`], so a
    /// directory, device, or oversized file is never read.
    ///
    /// `pub(crate)` so the WI#1012 regression test can feed it the `saved_to`
    /// path `http` returns for a workspace download.
    pub(crate) async fn read_image_bytes(&self, image_path: &str) -> Result<Vec<u8>, ToolError> {
        read_file_within_base(image_path, self.base_dir.as_deref(), MAX_IMAGE_SOURCE_BYTES).await
    }
}

#[async_trait]
impl Tool for ImageEditTool {
    fn name(&self) -> &str {
        "image_edit"
    }

    fn description(&self) -> &str {
        "Edit an existing image using an AI model. Provide the workspace path to the source image and a text prompt describing the desired edits."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let image_path_description = match &self.base_dir {
            Some(dir) => format!(
                "Absolute path to the source image inside the on-disk workspace {workspace} \
                 (for example '{workspace}/downloads/photo.jpg'), or a path relative to that \
                 workspace (for example 'downloads/photo.jpg'). The `http` tool's save_to \
                 returns a path here as `saved_to`; pass it unchanged.",
                workspace = dir.display()
            ),
            None => "Path to the source image under the on-disk workspace \
                     (for example 'downloads/photo.jpg')"
                .to_string(),
        };
        serde_json::json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "Text description of the edits to apply to the image",
                    "maxLength": 4000
                },
                "image_path": {
                    "type": "string",
                    "description": image_path_description
                }
            },
            "required": ["prompt", "image_path"]
        })
    }

    fn requires_sanitization(&self) -> bool {
        false
    }

    /// The tool reads a host file and uploads its bytes to the LLM provider.
    ///
    /// In a shared conversation that turns any room participant into a file
    /// exfiltration channel, so the v1 preflight and Engine V2 effect adapter
    /// refuse the call before execution (WI#1005).
    fn allows_shared_conversation(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        _ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();

        let prompt = params
            .get("prompt")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidParameters("Missing required 'prompt' parameter".to_string())
            })?;

        let image_path = params
            .get("image_path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidParameters("Missing required 'image_path' parameter".to_string())
            })?;

        if prompt.len() > 4000 {
            return Err(ToolError::InvalidParameters(
                "Prompt exceeds 4000 character limit".to_string(),
            ));
        }

        // Read binary image bytes directly from filesystem
        let image_bytes = self.read_image_bytes(image_path).await?;
        if image_bytes.is_empty() {
            return Err(ToolError::ExecutionFailed(
                "Source image file is empty".to_string(),
            ));
        }

        let media_type = super::media_type_from_path(image_path);

        // Use multipart form for image edit API
        let url = super::versioned_api_url(&self.api_base_url, "images/edits");

        let form = reqwest::multipart::Form::new()
            .text("model", self.model.clone())
            .text("prompt", prompt.to_string())
            .text("response_format", "b64_json")
            .part(
                "image",
                reqwest::multipart::Part::bytes(image_bytes)
                    .mime_str(&media_type)
                    .map_err(|e| ToolError::ExecutionFailed(format!("Invalid media type: {e}")))?
                    .file_name("image"),
            );

        let response = crate::net::tls_kex::send_observed(
            self.client
                .post(&url)
                .bearer_auth(self.api_key.expose_secret())
                .multipart(form),
        )
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("Image edit request failed: {e}")))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();

            // Fall back to generation if edits endpoint not available
            if status.as_u16() == 404 {
                tracing::warn!(
                    "Image edit endpoint returned 404, falling back to generation API. \
                     Note: the source image will NOT be used — a new image will be generated from the prompt alone."
                );
                return self.fallback_generate(prompt, start).await;
            }

            return Err(ToolError::ExecutionFailed(format!(
                "Image edit API returned {status}: {body}"
            )));
        }

        let resp: serde_json::Value = response.json().await.map_err(|e| {
            ToolError::ExecutionFailed(format!("Failed to parse image edit response: {e}"))
        })?;

        let edited_data = resp
            .pointer("/data/0/b64_json")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::ExecutionFailed("No image data in edit response".to_string())
            })?;

        let sentinel = serde_json::json!({
            "type": "image_generated",
            "data": format!("data:image/png;base64,{}", edited_data),
            "media_type": "image/png",
            "prompt": prompt,
            "source_path": image_path
        });

        Ok(ToolOutput::text(sentinel.to_string(), start.elapsed()))
    }
}

impl ImageEditTool {
    /// Fallback: generate a new image from the prompt when the edit endpoint is unavailable.
    ///
    /// The source image is NOT used — this generates a completely new image.
    /// The response includes a `note` field warning the user.
    async fn fallback_generate(
        &self,
        prompt: &str,
        start: std::time::Instant,
    ) -> Result<ToolOutput, ToolError> {
        let url = super::versioned_api_url(&self.api_base_url, "images/generations");

        let request_body = serde_json::json!({
            "model": &self.model,
            "prompt": prompt,
            "size": "1024x1024",
            "response_format": "b64_json",
            "n": 1
        });

        let response = crate::net::tls_kex::send_observed(
            self.client
                .post(&url)
                .bearer_auth(self.api_key.expose_secret())
                .json(&request_body),
        )
        .await
        .map_err(|e| {
            ToolError::ExecutionFailed(format!("Fallback image generation failed: {e}"))
        })?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(ToolError::ExecutionFailed(format!(
                "Fallback generation API returned {status}: {body}"
            )));
        }

        let resp: serde_json::Value = response.json().await.map_err(|e| {
            ToolError::ExecutionFailed(format!("Failed to parse fallback response: {e}"))
        })?;

        let image_data = resp
            .pointer("/data/0/b64_json")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::ExecutionFailed("No image data in fallback response".to_string())
            })?;

        let sentinel = serde_json::json!({
            "type": "image_generated",
            "data": format!("data:image/png;base64,{}", image_data),
            "media_type": "image/png",
            "prompt": prompt,
            "note": "Generated new image (edit endpoint unavailable — source image was NOT used)"
        });

        Ok(ToolOutput::text(sentinel.to_string(), start.elapsed()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::tool::ApprovalRequirement;
    use tempfile::TempDir;

    #[test]
    fn test_tool_metadata() {
        let tool = ImageEditTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "flux-1".to_string(),
            None,
        );
        assert_eq!(tool.name(), "image_edit");
        assert!(!tool.requires_sanitization());
        assert_eq!(
            tool.requires_approval(&serde_json::json!({})),
            ApprovalRequirement::Never
        );
    }

    #[tokio::test]
    async fn test_read_image_bytes_rejects_path_traversal() {
        let dir = TempDir::new().unwrap();
        let tool = ImageEditTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "flux-1".to_string(),
            Some(dir.path().to_path_buf()),
        );

        let result = tool.read_image_bytes("../../etc/passwd").await;
        assert!(
            result.is_err(),
            "Should reject path traversal, got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_read_image_bytes_rejects_absolute_path_outside_sandbox() {
        let dir = TempDir::new().unwrap();
        let tool = ImageEditTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "flux-1".to_string(),
            Some(dir.path().to_path_buf()),
        );

        let result = tool.read_image_bytes("/etc/passwd").await;
        assert!(
            result.is_err(),
            "Should reject absolute path outside sandbox, got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_read_image_bytes_allows_file_inside_base_dir() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("images")).unwrap();
        std::fs::write(dir.path().join("images/photo.png"), b"png-bytes").unwrap();
        let tool = ImageEditTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "flux-1".to_string(),
            Some(dir.path().to_path_buf()),
        );

        let bytes = tool
            .read_image_bytes("images/photo.png")
            .await
            .expect("file inside the base should be readable");
        assert_eq!(bytes, b"png-bytes");
    }

    #[tokio::test]
    async fn test_read_image_bytes_without_base_dir_fails_closed() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("photo.png");
        std::fs::write(&file, b"png-bytes").unwrap();
        let tool = ImageEditTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "flux-1".to_string(),
            None,
        );

        // `None` means no containment root is configured. The tool must refuse
        // every path rather than read the host filesystem.
        let absolute = tool.read_image_bytes(file.to_str().unwrap()).await;
        assert!(
            matches!(absolute, Err(ToolError::NotAuthorized(_))),
            "absolute path without a base must be refused, got: {absolute:?}"
        );

        let relative = tool.read_image_bytes("photo.png").await;
        assert!(
            matches!(relative, Err(ToolError::NotAuthorized(_))),
            "relative path without a base must be refused, got: {relative:?}"
        );
    }

    #[tokio::test]
    async fn test_read_image_bytes_rejects_null_byte() {
        let dir = TempDir::new().unwrap();
        let tool = ImageEditTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "flux-1".to_string(),
            Some(dir.path().to_path_buf()),
        );

        let result = tool.read_image_bytes("images/a\0b.png").await;
        assert!(
            matches!(result, Err(ToolError::NotAuthorized(_))),
            "null byte must be refused, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_read_image_bytes_rejects_directory() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("images")).unwrap();
        let tool = ImageEditTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "flux-1".to_string(),
            Some(dir.path().to_path_buf()),
        );

        let result = tool.read_image_bytes("images").await;
        assert!(
            matches!(result, Err(ToolError::NotAuthorized(_))),
            "a directory is not a regular file, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_read_image_bytes_rejects_file_over_cap() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("huge.png");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(MAX_IMAGE_SOURCE_BYTES + 1)
            .unwrap();
        let tool = ImageEditTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "flux-1".to_string(),
            Some(dir.path().to_path_buf()),
        );

        let result = tool.read_image_bytes("huge.png").await;
        assert!(
            matches!(result, Err(ToolError::ExecutionFailed(ref message)) if message.contains("limit")),
            "oversized file must be refused, got: {result:?}"
        );
    }

    #[test]
    fn test_allows_shared_conversation_returns_false() {
        let tool = ImageEditTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "flux-1".to_string(),
            None,
        );
        assert!(
            !tool.allows_shared_conversation(),
            "image_edit uploads host file bytes and must not run in shared conversations"
        );
    }

    /// WI#1012: a downloaded file under TMPDIR is not in the image tools'
    /// root, so the path is refused even though `http`'s save_to accepts it.
    #[tokio::test]
    async fn test_read_image_bytes_refuses_tmp_path_outside_workspace() {
        let workspace = TempDir::new().unwrap();
        let tmp_file = std::env::temp_dir().join("lunarwing-wi1012-image-edit.png");
        std::fs::write(&tmp_file, b"png-bytes").unwrap();
        let tool = ImageEditTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "flux-1".to_string(),
            Some(workspace.path().to_path_buf()),
        );

        let result = tool.read_image_bytes(tmp_file.to_str().unwrap()).await;
        let _ = std::fs::remove_file(&tmp_file);
        assert!(
            matches!(result, Err(ToolError::NotAuthorized(_))),
            "a TMPDIR path must be refused by image_edit, got: {result:?}"
        );
    }
}
