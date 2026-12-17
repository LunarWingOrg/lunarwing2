//! Shared policy for a declared setup `setting_path` (WI#1207).
//!
//! One definition of which setting paths an installed extension may read or
//! write for a declared setup field. Startup resolution, hot activation and
//! the setup wizard all call this, so a path that one path rejects cannot be
//! advertised or honoured by another. The namespace is matched against the
//! **installed** extension name (the artifact stem), never the `name` a
//! sidecar declares for itself.

/// Only these global (non-namespaced) setting paths may be used by extension
/// setup fields. Everything else must be under `extensions.<installed-name>.*`.
pub const ALLOWED_GLOBAL_SETUP_SETTING_PATHS: &[&str] = &[
    "llm_backend",
    "selected_model",
    "ollama_base_url",
    "openai_compatible_base_url",
];

/// Whether an installed extension may use `setting_path` for a setup field.
pub fn is_allowed_setup_setting_path(installed_name: &str, setting_path: &str) -> bool {
    let namespaced_prefix = format!("extensions.{installed_name}.");
    setting_path.starts_with(&namespaced_prefix)
        || ALLOWED_GLOBAL_SETUP_SETTING_PATHS.contains(&setting_path)
}
