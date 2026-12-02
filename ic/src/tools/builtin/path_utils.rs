//! Shared path validation utilities for tools that access the filesystem.
//!
//! This module provides secure path validation to prevent directory traversal
//! attacks and ensure paths stay within allowed sandboxes.

use std::path::{Path, PathBuf};

use tokio::io::AsyncReadExt;

use crate::tools::tool::ToolError;

/// Normalize a path by resolving `.` and `..` components lexically (no filesystem access).
///
/// This is critical for security: `std::fs::canonicalize` only works on paths that exist,
/// so for new files we must normalize without touching the filesystem.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                // Only pop if there's a normal component to pop (don't escape root/prefix)
                if components
                    .last()
                    .is_some_and(|c| matches!(c, std::path::Component::Normal(_)))
                {
                    components.pop();
                }
            }
            std::path::Component::CurDir => {}
            other => components.push(other),
        }
    }
    components.iter().collect()
}

/// Validate that a path is safe (no traversal attacks).
///
/// For sandboxed paths (base_dir is set), we normalize the joined path lexically
/// and then verify it lives under the canonical base. This prevents escapes through
/// non-existent parent directories where `canonicalize()` would fall back to the
/// raw (un-normalized) path.
///
/// # Arguments
/// * `path_str` - The path to validate
/// * `base_dir` - Optional base directory for sandboxing
///
/// # Returns
/// * `Ok(resolved_path)` - The canonicalized, validated path
/// * `Err(ToolError)` - If path escapes sandbox or is invalid
pub fn validate_path(path_str: &str, base_dir: Option<&Path>) -> Result<PathBuf, ToolError> {
    // First pass: reject null bytes and URL-encoded traversal
    // Note: We don't block `..` here because validate_path handles it by
    // normalizing lexically and checking sandbox containment
    if !is_path_safe_minimal(path_str) {
        return Err(ToolError::NotAuthorized(format!(
            "Path contains forbidden characters or sequences: {}",
            path_str
        )));
    }

    let path = PathBuf::from(path_str);

    // Resolve to absolute path
    let resolved = if path.is_absolute() {
        path.canonicalize()
            .unwrap_or_else(|_| normalize_lexical(&path))
    } else if let Some(base) = base_dir {
        let joined = base.join(&path);
        joined
            .canonicalize()
            .unwrap_or_else(|_| normalize_lexical(&joined))
    } else {
        let joined = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(&path);
        normalize_lexical(&joined)
    };

    // If base_dir is set, ensure the resolved path is within it
    if let Some(base) = base_dir {
        let base_canonical = base
            .canonicalize()
            .unwrap_or_else(|_| normalize_lexical(base));

        // For existing paths, canonicalize to resolve symlinks.
        // For non-existent paths, the lexical normalization above already removed
        // all `..` components, so starts_with is reliable.
        let check_path = if resolved.exists() {
            resolved.canonicalize().unwrap_or_else(|_| resolved.clone())
        } else {
            // Walk up to the nearest existing ancestor directory, canonicalize it,
            // then re-append the remaining tail. This handles the case where a
            // symlink sits above the new file.
            let mut ancestor = resolved.as_path();
            let mut tail_parts: Vec<&std::ffi::OsStr> = Vec::new();
            loop {
                if ancestor.exists() {
                    let canonical_ancestor = ancestor
                        .canonicalize()
                        .unwrap_or_else(|_| ancestor.to_path_buf());
                    let mut result = canonical_ancestor;
                    for part in tail_parts.into_iter().rev() {
                        result = result.join(part);
                    }
                    break result;
                }
                if let Some(name) = ancestor.file_name() {
                    tail_parts.push(name);
                }
                match ancestor.parent() {
                    Some(parent) if parent != ancestor => ancestor = parent,
                    _ => break resolved.clone(),
                }
            }
        };

        if !check_path.starts_with(&base_canonical) {
            return Err(ToolError::NotAuthorized(format!(
                "Path escapes sandbox: {}",
                path_str
            )));
        }
    }

    Ok(resolved)
}

/// Read a file that must live under `base_dir`.
///
/// This is the read-side counterpart to [`validate_path`] for tools that take
/// a file path from model output and send the bytes somewhere else (for
/// example the image tools, which upload them to an LLM provider).
///
/// Fails closed when `base_dir` is `None`: without a containment root there is
/// no reliable way to tell a workspace file from an arbitrary host path, so no
/// read is attempted. Otherwise [`validate_path`] refuses a path that escapes
/// the base in absolute or relative form (including through symlinks), a null
/// byte, and encoded traversal. The resolved path must be a regular file of at
/// most `max_bytes`, and both checks are repeated on the opened handle so a
/// swap between validation and open cannot bypass them.
pub async fn read_file_within_base(
    path_str: &str,
    base_dir: Option<&Path>,
    max_bytes: u64,
) -> Result<Vec<u8>, ToolError> {
    let base = base_dir.ok_or_else(|| {
        ToolError::NotAuthorized(
            "no base directory configured; refusing to read host files".to_string(),
        )
    })?;
    let resolved = validate_path(path_str, Some(base))?;

    let metadata = tokio::fs::symlink_metadata(&resolved)
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("Failed to stat file: {e}")))?;
    if !metadata.file_type().is_file() {
        return Err(ToolError::NotAuthorized(format!(
            "Path is not a regular file: {path_str}"
        )));
    }
    if metadata.len() > max_bytes {
        return Err(file_too_large(metadata.len(), max_bytes));
    }

    let file = tokio::fs::File::open(&resolved)
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("Failed to open file: {e}")))?;
    let opened = file
        .metadata()
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("Failed to stat file: {e}")))?;
    if !opened.is_file() {
        return Err(ToolError::NotAuthorized(format!(
            "Path is not a regular file: {path_str}"
        )));
    }
    if opened.len() > max_bytes {
        return Err(file_too_large(opened.len(), max_bytes));
    }

    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("Failed to read file: {e}")))?;
    if bytes.len() as u64 > max_bytes {
        return Err(file_too_large(bytes.len() as u64, max_bytes));
    }
    Ok(bytes)
}

fn file_too_large(len: u64, max_bytes: u64) -> ToolError {
    ToolError::ExecutionFailed(format!(
        "File is {len} bytes; the limit is {max_bytes} bytes"
    ))
}

/// Basic path safety check without requiring a base directory.
///
/// This is a fallback check that blocks obvious traversal attempts:
/// - Contains `..` components
/// - Contains null bytes
/// - Uses URL encoding to hide traversal
///
/// For stronger security, use validate_path() with a base_dir.
pub fn is_path_safe_basic(path: &str) -> bool {
    // Block path traversal
    if path.contains("..") {
        return false;
    }

    // Block null bytes (would panic in Path)
    if path.contains('\0') {
        return false;
    }

    // Block URL-encoded traversal attempts
    let lower = path.to_lowercase();
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
        return false;
    }

    true
}

/// Check for null bytes and URL-encoded traversal only.
/// Unlike is_path_safe_basic, this allows `..` in paths since validate_path
/// handles that by normalizing lexically and checking sandbox containment.
fn is_path_safe_minimal(path: &str) -> bool {
    if path.contains('\0') {
        return false;
    }

    let lower = path.to_lowercase();
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
        return false;
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_is_path_safe_basic_allows_normal_paths() {
        assert!(is_path_safe_basic("/tmp/file.txt"));
        assert!(is_path_safe_basic("documents/report.pdf"));
        assert!(is_path_safe_basic("my-file.png"));
    }

    #[test]
    fn test_is_path_safe_basic_rejects_traversal() {
        assert!(!is_path_safe_basic("../etc/passwd"));
        assert!(!is_path_safe_basic("foo/../bar"));
        assert!(!is_path_safe_basic("foo/bar/../../secret"));
    }

    #[test]
    fn test_is_path_safe_basic_rejects_null_bytes() {
        assert!(!is_path_safe_basic("file\0.txt"));
        assert!(!is_path_safe_basic("/tmp/test\0.txt"));
    }

    #[test]
    fn test_is_path_safe_basic_rejects_url_encoding() {
        assert!(!is_path_safe_basic("%2e%2e%2fetc/passwd"));
        assert!(!is_path_safe_basic("foo%2fbar"));
        assert!(!is_path_safe_basic("test%5cpath"));
    }

    #[test]
    fn test_validate_path_allows_within_sandbox() {
        let dir = tempdir().unwrap();
        let result = validate_path("subdir/file.txt", Some(dir.path()));
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_path_rejects_traversal_nonexistent_parent() {
        let dir = tempdir().unwrap();
        // Create a sibling directory structure to test escape
        // Try to escape to parent and access /etc/passwd
        let result = validate_path("../etc/passwd", Some(dir.path()));
        assert!(result.is_err());
    }

    #[test]
    fn test_validate_path_rejects_relative_traversal() {
        let dir = tempdir().unwrap();
        let result = validate_path("../../etc/passwd", Some(dir.path()));
        assert!(result.is_err());
    }

    #[test]
    fn test_validate_path_allows_valid_nested_write() {
        let dir = tempdir().unwrap();
        let result = validate_path("subdir/newfile.txt", Some(dir.path()));
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_path_allows_dot_dot_within_sandbox() {
        let dir = tempdir().unwrap();
        // This should be allowed as it stays within the sandbox
        let result = validate_path("a/b/../c.txt", Some(dir.path()));
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_read_file_within_base_allows_file_inside_base() {
        let dir = tempdir().unwrap();
        std::fs::create_dir(dir.path().join("images")).unwrap();
        std::fs::write(dir.path().join("images/photo.png"), b"png-bytes").unwrap();

        let bytes = read_file_within_base("images/photo.png", Some(dir.path()), 1024)
            .await
            .expect("file inside the base should be readable");
        assert_eq!(bytes, b"png-bytes");
    }

    #[tokio::test]
    async fn test_read_file_within_base_rejects_absolute_path_outside_base() {
        let dir = tempdir().unwrap();
        let result = read_file_within_base("/etc/hostname", Some(dir.path()), 1024).await;
        assert!(
            matches!(result, Err(ToolError::NotAuthorized(_))),
            "out-of-base absolute path must be refused, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_read_file_within_base_rejects_relative_traversal() {
        let dir = tempdir().unwrap();
        let result = read_file_within_base("../../etc/passwd", Some(dir.path()), 1024).await;
        assert!(
            matches!(result, Err(ToolError::NotAuthorized(_))),
            "relative escape must be refused, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_read_file_within_base_rejects_null_byte() {
        let dir = tempdir().unwrap();
        let result = read_file_within_base("images/a\0b.png", Some(dir.path()), 1024).await;
        assert!(
            matches!(result, Err(ToolError::NotAuthorized(_))),
            "null byte must be refused, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_read_file_within_base_rejects_directory() {
        let dir = tempdir().unwrap();
        std::fs::create_dir(dir.path().join("images")).unwrap();

        let result = read_file_within_base("images", Some(dir.path()), 1024).await;
        assert!(
            matches!(result, Err(ToolError::NotAuthorized(_))),
            "a directory is not a regular file, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_read_file_within_base_rejects_file_over_cap() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("big.bin"), b"12345678").unwrap();

        let result = read_file_within_base("big.bin", Some(dir.path()), 4).await;
        assert!(
            matches!(result, Err(ToolError::ExecutionFailed(ref message)) if message.contains("limit")),
            "oversized file must be refused, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_read_file_within_base_fails_closed_without_base() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("photo.png"), b"png-bytes").unwrap();
        let absolute = dir.path().join("photo.png");

        // `None` means the tool has no filesystem root to contain reads
        // against, so every path is refused rather than read from the host.
        let result = read_file_within_base(absolute.to_str().unwrap(), None, 1024).await;
        assert!(
            matches!(result, Err(ToolError::NotAuthorized(_))),
            "absolute path without a base must be refused, got: {result:?}"
        );

        let result = read_file_within_base("photo.png", None, 1024).await;
        assert!(
            matches!(result, Err(ToolError::NotAuthorized(_))),
            "relative path without a base must be refused, got: {result:?}"
        );
    }
}
