//! Image analysis tool using vision-capable LLM models.

use std::path::PathBuf;

use async_trait::async_trait;
use base64::Engine;
use secrecy::{ExposeSecret, SecretString};

use crate::context::JobContext;
use crate::tools::builtin::path_utils::read_file_within_base;
use crate::tools::tool::{Tool, ToolError, ToolOutput};

/// Maximum bytes of a source image accepted for analysis (20 MiB).
///
/// Bounds both the in-memory read and the base64 data URL sent to the vision
/// provider. Below `http`'s 50 MB `save_to` cap and large enough for typical
/// high-resolution PNG/JPEG sources.
const MAX_IMAGE_SOURCE_BYTES: u64 = 20 * 1024 * 1024;

/// Tool for analyzing images using a vision-capable model.
pub struct ImageAnalyzeTool {
    /// API base URL.
    api_base_url: String,
    /// Bearer token for API auth.
    api_key: SecretString,
    /// Vision-capable model name.
    model: String,
    /// HTTP client.
    client: reqwest::Client,
    /// Optional base directory for resolving relative image paths.
    base_dir: Option<PathBuf>,
}

impl ImageAnalyzeTool {
    /// Create a new image analysis tool.
    pub fn new(
        api_base_url: String,
        api_key: String,
        model: String,
        base_dir: Option<PathBuf>,
    ) -> Self {
        let client = crate::net::tls_kex::observed_client_builder()
            .timeout(std::time::Duration::from_secs(120))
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
    /// (WI#1002/WI#1005). A tool built without a base directory fails closed.
    /// The file must be a regular file of at most [`MAX_IMAGE_SOURCE_BYTES`],
    /// so a directory, device, or oversized file is never read.
    ///
    /// `pub(crate)` so the WI#1012 regression test can feed it the `saved_to`
    /// path `http` returns for a workspace download.
    pub(crate) async fn read_image_bytes(&self, image_path: &str) -> Result<Vec<u8>, ToolError> {
        read_file_within_base(image_path, self.base_dir.as_deref(), MAX_IMAGE_SOURCE_BYTES).await
    }
}

#[async_trait]
impl Tool for ImageAnalyzeTool {
    fn name(&self) -> &str {
        "image_analyze"
    }

    fn description(&self) -> &str {
        "Analyze an image using a vision-capable AI model. Provide a workspace path to the image and an optional analysis question."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let image_path_description = match &self.base_dir {
            Some(dir) => format!(
                "Absolute path to the image file inside the on-disk workspace {workspace} \
                 (for example '{workspace}/downloads/photo.jpg'), or a path relative to that \
                 workspace (for example 'downloads/photo.jpg'). The `http` tool's save_to \
                 returns a path here as `saved_to`; pass it unchanged.",
                workspace = dir.display()
            ),
            None => "Path to the image file under the on-disk workspace \
                     (for example 'downloads/photo.jpg')"
                .to_string(),
        };
        serde_json::json!({
            "type": "object",
            "properties": {
                "image_path": {
                    "type": "string",
                    "description": image_path_description
                },
                "question": {
                    "type": "string",
                    "description": "Specific question to answer about the image. Defaults to general analysis.",
                    "default": "Describe this image in detail."
                }
            },
            "required": ["image_path"]
        })
    }

    fn requires_sanitization(&self) -> bool {
        true
    }

    /// The tool reads a host file and sends its bytes to the vision provider.
    ///
    /// In a shared conversation that lets any room participant read the
    /// owner's files through the model's description, so the v1 preflight and
    /// Engine V2 effect adapter refuse the call before execution (WI#1002).
    fn allows_shared_conversation(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        _ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();

        let image_path = params
            .get("image_path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidParameters("Missing required 'image_path' parameter".to_string())
            })?;

        let question = params
            .get("question")
            .and_then(|v| v.as_str())
            .unwrap_or("Describe this image in detail.");

        // Read binary image bytes directly from filesystem
        let image_bytes = self.read_image_bytes(image_path).await?;
        if image_bytes.is_empty() {
            return Err(ToolError::ExecutionFailed(
                "Image file is empty".to_string(),
            ));
        }

        let media_type = super::media_type_from_path(image_path);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&image_bytes);
        let data_url = format!("data:{media_type};base64,{b64}");

        // Call vision model via chat completions API
        let url = super::versioned_api_url(&self.api_base_url, "chat/completions");

        let request_body = serde_json::json!({
            "model": &self.model,
            "messages": [{
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": question
                    },
                    {
                        "type": "image_url",
                        "image_url": {
                            "url": data_url
                        }
                    }
                ]
            }],
            "max_tokens": 2048
        });

        let response = crate::net::tls_kex::send_observed(
            self.client
                .post(&url)
                .bearer_auth(self.api_key.expose_secret())
                .json(&request_body),
        )
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("Vision API request failed: {e}")))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(ToolError::ExecutionFailed(format!(
                "Vision API returned {status}: {body}"
            )));
        }

        let resp: serde_json::Value = response.json().await.map_err(|e| {
            ToolError::ExecutionFailed(format!("Failed to parse vision API response: {e}"))
        })?;

        let analysis = resp
            .pointer("/choices/0/message/content")
            .and_then(|v| v.as_str())
            .unwrap_or("No analysis available.");

        Ok(ToolOutput::text(analysis, start.elapsed()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::media_type_from_path;
    use super::*;
    use crate::tools::tool::ApprovalRequirement;
    use tempfile::TempDir;

    #[test]
    fn test_media_type_detection() {
        assert_eq!(media_type_from_path("photo.png"), "image/png");
        assert_eq!(media_type_from_path("photo.jpg"), "image/jpeg");
        assert_eq!(media_type_from_path("photo.jpeg"), "image/jpeg");
        assert_eq!(media_type_from_path("photo.gif"), "image/gif");
        assert_eq!(media_type_from_path("photo.webp"), "image/webp");
        assert_eq!(media_type_from_path("photo.bmp"), "image/bmp");
        assert_eq!(media_type_from_path("photo.svg"), "image/svg+xml");
    }

    #[test]
    fn test_requires_approval_returns_never() {
        let tool = ImageAnalyzeTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "gpt-4o".to_string(),
            None,
        );
        assert_eq!(
            tool.requires_approval(&serde_json::json!({})),
            ApprovalRequirement::Never
        );
    }

    #[tokio::test]
    async fn test_read_image_bytes_rejects_path_traversal() {
        let dir = TempDir::new().unwrap();
        let tool = ImageAnalyzeTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "gpt-4o".to_string(),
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
        let tool = ImageAnalyzeTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "gpt-4o".to_string(),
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
        let tool = ImageAnalyzeTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "gpt-4o".to_string(),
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
        let tool = ImageAnalyzeTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "gpt-4o".to_string(),
            None,
        );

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
        let tool = ImageAnalyzeTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "gpt-4o".to_string(),
            Some(dir.path().to_path_buf()),
        );

        let result = tool.read_image_bytes("images/a\0b.png").await;
        assert!(
            matches!(result, Err(ToolError::NotAuthorized(_))),
            "null byte must be refused, got: {result:?}"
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
        let tool = ImageAnalyzeTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "gpt-4o".to_string(),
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
        let tool = ImageAnalyzeTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "gpt-4o".to_string(),
            None,
        );
        assert!(
            !tool.allows_shared_conversation(),
            "image_analyze sends host file bytes to a provider and must not run in shared conversations"
        );
    }

    /// WI#1012: a downloaded file under TMPDIR is not in the image tools'
    /// root, so the path is refused even though `http`'s save_to accepts it.
    #[tokio::test]
    async fn test_read_image_bytes_refuses_tmp_path_outside_workspace() {
        let workspace = TempDir::new().unwrap();
        let tmp_file = std::env::temp_dir().join("lunarwing-wi1012-image-analyze.png");
        std::fs::write(&tmp_file, b"png-bytes").unwrap();
        let tool = ImageAnalyzeTool::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "gpt-4o".to_string(),
            Some(workspace.path().to_path_buf()),
        );

        let result = tool.read_image_bytes(tmp_file.to_str().unwrap()).await;
        let _ = std::fs::remove_file(&tmp_file);
        assert!(
            matches!(result, Err(ToolError::NotAuthorized(_))),
            "a TMPDIR path must be refused by image_analyze, got: {result:?}"
        );
    }
}
