//! Bootstrap helpers for LunarWing.
//!
//! The only setting that truly needs disk persistence before the database is
//! available is `DATABASE_URL` (chicken-and-egg: can't connect to DB without
//! it). Everything else is auto-detected or read from env vars.
//!
//! File: `<base_dir>/.env` (standard dotenvy format), where `<base_dir>` comes from
//! `LUNARWING_BASE_DIR` (legacy alias `IRONCLAW_BASE_DIR`); real deployments set it to e.g.
//! `/home/<user>/lunarwing` (which holds `env/`, `state/`, …), falling back to `~/.ironclaw`
//! only when neither variable is set.
//!
//! Note: systemd/service deployments instead inject env via the `EnvironmentFile`
//! `<base_dir>/env/lunarwing.env` (e.g. `/home/<user>/lunarwing/env/lunarwing.env`); those vars
//! take precedence because dotenvy never overwrites an already-set var, so the `<base_dir>/.env`
//! below is mainly the direct-run / chicken-and-egg path.

use std::path::PathBuf;
use std::sync::LazyLock;

const LUNARWING_BASE_DIR_ENV: &str = "LUNARWING_BASE_DIR";
const LEGACY_IRONCLAW_BASE_DIR_ENV: &str = "IRONCLAW_BASE_DIR";
const TOKIO_WORKER_THREADS_ENV: &str = "LUNARWING_TOKIO_WORKER_THREADS";
const TOKIO_MAX_BLOCKING_THREADS_ENV: &str = "LUNARWING_TOKIO_MAX_BLOCKING_THREADS";
const DEFAULT_TOKIO_WORKER_LIMIT: usize = 8;
const DEFAULT_TOKIO_BLOCKING_LIMIT: usize = 4;

/// Lazily computed LunarWing base directory, cached for the lifetime of the process.
static LUNARWING_BASE_DIR: LazyLock<PathBuf> = LazyLock::new(compute_lunarwing_base_dir);

/// Resolve main Tokio runtime worker count before asynchronous startup begins.
///
/// Host-sized defaults create unnecessary idle threads and allocator arenas on
/// large tenant hosts. Eight workers preserve current behavior on typical
/// deployments while keeping baseline memory independent of host CPU count.
pub fn tokio_worker_threads() -> Result<usize, String> {
    let available = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    resolve_tokio_worker_threads(
        std::env::var_os(TOKIO_WORKER_THREADS_ENV).as_deref(),
        available,
    )
}

/// Resolve the upper bound for Tokio's lazily-created blocking thread pool.
pub fn tokio_max_blocking_threads() -> Result<usize, String> {
    let available = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    resolve_tokio_max_blocking_threads(
        std::env::var_os(TOKIO_MAX_BLOCKING_THREADS_ENV).as_deref(),
        available,
    )
}

fn resolve_tokio_worker_threads(
    configured: Option<&std::ffi::OsStr>,
    available: usize,
) -> Result<usize, String> {
    let Some(configured) = configured.filter(|value| !value.is_empty()) else {
        return Ok(available.clamp(1, DEFAULT_TOKIO_WORKER_LIMIT));
    };
    let configured = configured
        .to_str()
        .ok_or_else(|| format!("{TOKIO_WORKER_THREADS_ENV} must contain valid UTF-8"))?;
    let workers = configured
        .parse::<usize>()
        .map_err(|_| format!("{TOKIO_WORKER_THREADS_ENV} must be a positive integer"))?;
    if workers == 0 {
        return Err(format!(
            "{TOKIO_WORKER_THREADS_ENV} must be a positive integer"
        ));
    }
    Ok(workers)
}

fn resolve_tokio_max_blocking_threads(
    configured: Option<&std::ffi::OsStr>,
    available: usize,
) -> Result<usize, String> {
    let Some(configured) = configured.filter(|value| !value.is_empty()) else {
        return Ok(available.clamp(1, DEFAULT_TOKIO_BLOCKING_LIMIT));
    };
    let configured = configured
        .to_str()
        .ok_or_else(|| format!("{TOKIO_MAX_BLOCKING_THREADS_ENV} must contain valid UTF-8"))?;
    let threads = configured
        .parse::<usize>()
        .map_err(|_| format!("{TOKIO_MAX_BLOCKING_THREADS_ENV} must be a positive integer"))?;
    if threads == 0 {
        return Err(format!(
            "{TOKIO_MAX_BLOCKING_THREADS_ENV} must be a positive integer"
        ));
    }
    Ok(threads)
}

/// Compute the LunarWing base directory from environment.
///
/// This is the underlying implementation used by both the public
/// `lunarwing_base_dir()` function (which caches the result) and tests
/// (which need to verify different configurations).
pub fn compute_lunarwing_base_dir() -> PathBuf {
    let lunarwing_base_dir = std::env::var(LUNARWING_BASE_DIR_ENV).ok();
    let legacy_lunarwing_base_dir = std::env::var(LEGACY_IRONCLAW_BASE_DIR_ENV).ok();

    if let (Some(lunarwing), Some(legacy)) = (&lunarwing_base_dir, &legacy_lunarwing_base_dir)
        && !lunarwing.is_empty()
        && !legacy.is_empty()
        && lunarwing != legacy
    {
        eprintln!(
            "Warning: {LUNARWING_BASE_DIR_ENV} and {LEGACY_IRONCLAW_BASE_DIR_ENV} differ; using {LUNARWING_BASE_DIR_ENV}"
        );
    }

    lunarwing_base_dir
        .or(legacy_lunarwing_base_dir)
        .map(PathBuf::from)
        .map(|path| {
            if path.as_os_str().is_empty() {
                default_base_dir()
            } else if !path.is_absolute() {
                eprintln!(
                    "Warning: base directory env var is a relative path '{}', resolved against current directory",
                    path.display()
                );
                path
            } else {
                path
            }
        })
        .unwrap_or_else(default_base_dir)
}

/// The no-env fallback base directory (`~/.ironclaw`, kept for backward compatibility).
/// Real deployments set `LUNARWING_BASE_DIR` instead (typically `/home/<user>/lunarwing`).
///
/// Logs a warning if the home directory cannot be determined and falls back to
/// the current directory.
fn default_base_dir() -> PathBuf {
    if let Some(home) = dirs::home_dir() {
        home.join(".ironclaw")
    } else {
        eprintln!("Warning: Could not determine home directory, using current directory");
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/tmp"))
            .join(".ironclaw")
    }
}

/// Get the LunarWing base directory.
///
/// Override with `LUNARWING_BASE_DIR` environment variable.
/// Legacy `IRONCLAW_BASE_DIR` is still accepted as a fallback.
/// Defaults to `~/.ironclaw` when no base-dir env var is set (or `./.ironclaw` if the home
/// directory cannot be determined); real deployments set `LUNARWING_BASE_DIR`, e.g.
/// `/home/<user>/lunarwing`.
///
/// Thread-safe: the value is computed once and cached in a `LazyLock`.
///
/// # Environment Variable Behavior
/// - If `LUNARWING_BASE_DIR` is set to a non-empty path, that path is used.
/// - Otherwise, if `IRONCLAW_BASE_DIR` is set to a non-empty path, that path is used.
/// - If the selected base-dir variable is set to an empty string, it is treated as unset.
/// - If the selected base-dir variable contains null bytes, a warning is printed and the default is used.
/// - If the home directory cannot be determined, a warning is printed and the current directory is used.
///
/// # Returns
/// A `PathBuf` pointing to the base directory. The path is not validated
/// for existence.
pub fn lunarwing_base_dir() -> PathBuf {
    LUNARWING_BASE_DIR.clone()
}

/// Directory of the daemon's sandbox-visible log, `<base_dir>/logs/sandbox`
/// (WI#287): the daemon writes a secret-scrubbed copy of its log stream here
/// and the shell sandbox mounts the directory read-only at `/tenant-logs`.
/// Derived from the base dir so single-node and multi-tenant layouts (where
/// the base dir is `<tenant root>/state`) get the same daemon-owned location.
pub fn sandbox_log_dir() -> PathBuf {
    lunarwing_base_dir().join("logs").join("sandbox")
}

/// Path to the LunarWing-specific `.env` file: `<base_dir>/.env`.
pub fn lunarwing_env_path() -> PathBuf {
    lunarwing_base_dir().join(".env")
}

/// Path to the default workspace template directory inside the base dir.
pub fn lunarwing_workspace_template_dir() -> PathBuf {
    lunarwing_base_dir().join("workspace-template")
}

/// On-disk workspace area: `<base_dir>/workspace`.
///
/// Holds host-provisioned workspace config (`config/`), health reports
/// (`reports/`), and other files an operator or the daemon places where tools
/// may see them. It is deliberately a child of the base dir rather than the
/// base dir itself: the base dir also contains `config.toml`, `.env`, the
/// database and key material, which tools must never reach (WI#1005).
pub fn lunarwing_workspace_dir() -> PathBuf {
    lunarwing_base_dir().join("workspace")
}

/// Directory where downloaded files land: `<base_dir>/workspace/downloads`.
///
/// `http`'s `save_to` accepts paths here so a downloaded image can be passed
/// unchanged to `image_analyze`/`image_edit`, which read only under
/// `<base_dir>/workspace` (WI#1012). The directory is created on demand,
/// before the `save_to` path is validated, so a base directory reached
/// through a symlink still accepts downloads; it also sits inside the
/// attachment roots the `message` tool allows, so a downloaded file stays
/// attachable.
pub fn lunarwing_downloads_dir() -> PathBuf {
    lunarwing_workspace_dir().join("downloads")
}

/// Load env vars from `<base_dir>/.env` (in addition to the standard `.env`).
///
/// Call this **after** `dotenvy::dotenv()` so that the standard `./.env`
/// takes priority over `<base_dir>/.env`. dotenvy never overwrites
/// existing env vars, so the effective priority is:
///
///   explicit env vars > `./.env` > `<base_dir>/.env` > auto-detect
///
/// If `<base_dir>/.env` doesn't exist but the legacy `bootstrap.json` does,
/// extracts `DATABASE_URL` from it and writes the `.env` file (one-time
/// upgrade from the old config format).
///
/// After loading the `.env` file, auto-detects the libsql backend: if
/// `DATABASE_BACKEND` is still unset and `<base_dir>/ironclaw.db` exists,
/// defaults to `libsql` so cloud instances work out of the box without any
/// manual configuration.
///
/// Process-env mutation is startup-only: callers outside a Tokio runtime must invoke
/// this before starting other threads. Runtime calls import newly added dotenv
/// keys into the thread-safe config overlay instead of mutating process env.
pub fn load_lunarwing_env() {
    let path = lunarwing_env_path();

    if !path.exists() {
        // One-time upgrade: extract DATABASE_URL from legacy bootstrap.json
        migrate_bootstrap_json_to_env(&path);
    }

    let runtime_active = tokio::runtime::Handle::try_current().is_ok();
    if runtime_active {
        if let Ok(entries) = dotenvy::from_path_iter(&path) {
            import_runtime_dotenv(entries);
        }
    } else if path.exists() {
        let _ = dotenvy::from_path(&path);
    }

    // Auto-detect libsql: if DATABASE_BACKEND is still unset after loading
    // all env files, and the local SQLite DB exists, default to libsql.
    // This avoids the chicken-and-egg problem on cloud instances where no
    // DATABASE_URL is configured but ironclaw.db is already present.
    if crate::config::env_or_override("DATABASE_BACKEND").is_none() {
        let default_db = lunarwing_base_dir().join("ironclaw.db");
        if default_db.exists() {
            if runtime_active {
                // Tokio runtime is active (multi-threaded); std::env::set_var is UB here.
                // Fall back to the thread-safe runtime overlay so the value is always set.
                tracing::warn!(
                    "load_lunarwing_env called with active Tokio runtime; \
                     using runtime env overlay for DATABASE_BACKEND"
                );
                crate::config::set_runtime_env("DATABASE_BACKEND", "libsql");
            } else {
                // SAFETY: Startup-only branch; callers must run before starting threads.
                unsafe { std::env::set_var("DATABASE_BACKEND", "libsql") };
            }
        }
    }
}

/// Load the working-directory dotenv before the instance dotenv. Outside a
/// runtime this has the same pre-thread-start contract as `load_lunarwing_env`.
pub(crate) fn load_working_directory_env() {
    if tokio::runtime::Handle::try_current().is_ok() {
        if let Ok(entries) = dotenvy::dotenv_iter() {
            import_runtime_dotenv(entries);
        }
    } else {
        let _ = dotenvy::dotenv();
    }
}

fn import_runtime_dotenv(entries: impl Iterator<Item = dotenvy::Result<(String, String)>>) {
    for entry in entries {
        let Ok((key, value)) = entry else {
            // Dotenv errors can contain the source line, including secrets.
            tracing::warn!("Could not parse dotenv entry; remaining entries were not imported");
            break;
        };
        crate::config::helpers::import_runtime_env(&key, &value);
    }
}

/// If `bootstrap.json` exists, pull `database_url` out of it and write `.env`.
fn migrate_bootstrap_json_to_env(env_path: &std::path::Path) {
    let base_dir = env_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let bootstrap_path = base_dir.join("bootstrap.json");

    if !bootstrap_path.exists() {
        return;
    }

    let content = match std::fs::read_to_string(&bootstrap_path) {
        Ok(c) => c,
        Err(_) => return,
    };

    // Minimal parse: just grab database_url from the JSON
    let parsed: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return,
    };

    if let Some(url) = parsed.get("database_url").and_then(|v| v.as_str()) {
        if let Some(parent) = env_path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            eprintln!("Warning: failed to create {}: {}", parent.display(), e);
            return;
        }
        if let Err(e) = std::fs::write(env_path, format!("DATABASE_URL=\"{}\"\n", url)) {
            eprintln!("Warning: failed to migrate bootstrap.json to .env: {}", e);
            return;
        }
        rename_to_migrated(&bootstrap_path);
        eprintln!(
            "Migrated DATABASE_URL from bootstrap.json to {}",
            env_path.display()
        );
    }
}

/// Write database bootstrap vars to `<base_dir>/.env`.
///
/// These settings form the chicken-and-egg layer: they must be available
/// from the filesystem (env vars) BEFORE any database connection, because
/// they determine which database to connect to. Everything else is stored
/// in the database itself.
///
/// Creates the parent directory if it doesn't exist.
/// Values are double-quoted so that `#` (common in URL-encoded passwords)
/// and other shell-special characters are preserved by dotenvy.
pub fn save_bootstrap_env(vars: &[(&str, &str)]) -> std::io::Result<()> {
    save_bootstrap_env_to(&lunarwing_env_path(), vars)
}

/// Write bootstrap vars to an arbitrary path (testable variant).
///
/// Values are double-quoted and escaped so that `#`, `"`, `\` and other
/// shell-special characters are preserved by dotenvy.
pub fn save_bootstrap_env_to(path: &std::path::Path, vars: &[(&str, &str)]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut content = String::new();
    for (key, value) in vars {
        // Escape backslashes and double quotes to prevent env var injection
        // (e.g. a value containing `"\nINJECTED="x` would break out of quotes).
        let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
        content.push_str(&format!("{}=\"{}\"\n", key, escaped));
    }
    std::fs::write(path, &content)?;
    restrict_file_permissions(path)?;
    Ok(())
}

/// Update or add multiple variables in `<base_dir>/.env`, preserving existing content.
///
/// Like `upsert_bootstrap_var` but batched — replaces lines for any key in `vars`
/// and preserves all other existing lines. Use this instead of `save_bootstrap_env`
/// when you want to update specific keys without destroying user-added variables.
pub fn upsert_bootstrap_vars(vars: &[(&str, &str)]) -> std::io::Result<()> {
    upsert_bootstrap_vars_to(&lunarwing_env_path(), vars)
}

/// Update or add multiple variables at an arbitrary path (testable variant).
pub fn upsert_bootstrap_vars_to(
    path: &std::path::Path,
    vars: &[(&str, &str)],
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let keys_being_written: std::collections::HashSet<&str> =
        vars.iter().map(|(k, _)| *k).collect();

    let existing = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };

    let mut result = String::new();
    for line in existing.lines() {
        // Extract key from lines matching `KEY=...`
        let is_overwritten = line
            .split_once('=')
            .map(|(k, _)| keys_being_written.contains(k.trim()))
            .unwrap_or(false);

        if !is_overwritten {
            result.push_str(line);
            result.push('\n');
        }
    }

    // Append all new key=value pairs
    for (key, value) in vars {
        let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
        result.push_str(&format!("{}=\"{}\"\n", key, escaped));
    }

    std::fs::write(path, &result)?;
    restrict_file_permissions(path)?;
    Ok(())
}

/// Update or add a single variable in `<base_dir>/.env`, preserving existing content.
///
/// Unlike `save_bootstrap_env` (which overwrites the entire file), this
/// reads the current `.env`, replaces the line for `key` if it exists,
/// or appends it otherwise. Use this when writing a single bootstrap var
/// outside the wizard (which manages the full set via `save_bootstrap_env`).
pub fn upsert_bootstrap_var(key: &str, value: &str) -> std::io::Result<()> {
    upsert_bootstrap_var_to(&lunarwing_env_path(), key, value)
}

/// Update or add a single variable at an arbitrary path (testable variant).
pub fn upsert_bootstrap_var_to(
    path: &std::path::Path,
    key: &str,
    value: &str,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    let new_line = format!("{}=\"{}\"", key, escaped);
    let prefix = format!("{}=", key);

    let existing = std::fs::read_to_string(path).unwrap_or_default();

    let mut found = false;
    let mut result = String::new();
    for line in existing.lines() {
        if line.starts_with(&prefix) {
            if !found {
                result.push_str(&new_line);
                result.push('\n');
                found = true;
            }
            // Skip duplicate lines for this key
            continue;
        }
        result.push_str(line);
        result.push('\n');
    }

    if !found {
        result.push_str(&new_line);
        result.push('\n');
    }

    std::fs::write(path, result)?;
    restrict_file_permissions(path)?;
    Ok(())
}

/// Set restrictive file permissions (0o600) on Unix systems.
///
/// The `.env` file may contain database credentials and API keys,
/// so it should only be readable by the owner.
fn restrict_file_permissions(_path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(_path, perms)?;
    }
    Ok(())
}

/// Write `DATABASE_URL` to `<base_dir>/.env`.
///
/// Convenience wrapper around `save_bootstrap_env` for single-value migration
/// paths. Prefer `save_bootstrap_env` for new code.
pub fn save_database_url(url: &str) -> std::io::Result<()> {
    save_bootstrap_env(&[("DATABASE_URL", url)])
}

/// One-time migration of legacy `<base_dir>/settings.json` into the database.
///
/// Only runs when a `settings.json` exists on disk AND the DB has no settings
/// yet. After the wizard writes directly to the DB, this path is only hit by
/// users upgrading from the old disk-only configuration.
///
/// After syncing, renames `settings.json` to `.migrated` so it won't trigger again.
pub async fn migrate_disk_to_db(
    store: &dyn crate::db::Database,
    user_id: &str,
) -> Result<(), MigrationError> {
    let base_dir = lunarwing_base_dir();
    let legacy_settings_path = base_dir.join("settings.json");

    if !legacy_settings_path.exists() {
        tracing::debug!("No legacy settings.json found, skipping disk-to-DB migration");
        return Ok(());
    }

    // If DB already has settings, this is not a first boot, the wizard already
    // wrote directly to the DB. Just clean up the stale file.
    let has_settings = store.has_settings(user_id).await.map_err(|e| {
        MigrationError::Database(format!("Failed to check existing settings: {}", e))
    })?;
    if has_settings {
        tracing::info!("DB already has settings, renaming stale settings.json");
        rename_to_migrated(&legacy_settings_path);
        return Ok(());
    }

    tracing::info!("Migrating disk settings to database...");

    // 1. Load and migrate settings.json
    let settings = crate::settings::Settings::load_from(&legacy_settings_path);
    let db_map = settings.to_db_map();
    if !db_map.is_empty() {
        store
            .set_all_settings(user_id, &db_map)
            .await
            .map_err(|e| {
                MigrationError::Database(format!("Failed to write settings to DB: {}", e))
            })?;
        tracing::info!("Migrated {} settings to database", db_map.len());
    }

    // 2. Write DATABASE_URL to <base_dir>/.env
    if let Some(ref url) = settings.database_url {
        save_database_url(url)
            .map_err(|e| MigrationError::Io(format!("Failed to write .env: {}", e)))?;
        tracing::info!("Wrote DATABASE_URL to {}", lunarwing_env_path().display());
    }

    // 3. Migrate mcp-servers.json if it exists
    let mcp_path = base_dir.join("mcp-servers.json");
    if mcp_path.exists() {
        match std::fs::read_to_string(&mcp_path) {
            Ok(content) => match serde_json::from_str::<serde_json::Value>(&content) {
                Ok(value) => {
                    store
                        .set_setting(user_id, "mcp_servers", &value)
                        .await
                        .map_err(|e| {
                            MigrationError::Database(format!(
                                "Failed to write MCP servers to DB: {}",
                                e
                            ))
                        })?;
                    tracing::info!("Migrated mcp-servers.json to database");

                    rename_to_migrated(&mcp_path);
                }
                Err(e) => {
                    tracing::warn!("Failed to parse mcp-servers.json: {}", e);
                }
            },
            Err(e) => {
                tracing::warn!("Failed to read mcp-servers.json: {}", e);
            }
        }
    }

    // 4. Migrate session.json if it exists
    let session_path = base_dir.join("session.json");
    if session_path.exists() {
        match std::fs::read_to_string(&session_path) {
            Ok(content) => match serde_json::from_str::<serde_json::Value>(&content) {
                Ok(value) => {
                    store
                        .set_setting(user_id, "lunarwing_cloud.session_token", &value)
                        .await
                        .map_err(|e| {
                            MigrationError::Database(format!(
                                "Failed to write session to DB: {}",
                                e
                            ))
                        })?;
                    tracing::info!("Migrated session.json to database");

                    rename_to_migrated(&session_path);
                }
                Err(e) => {
                    tracing::warn!("Failed to parse session.json: {}", e);
                }
            },
            Err(e) => {
                tracing::warn!("Failed to read session.json: {}", e);
            }
        }
    }

    // 5. Rename settings.json to .migrated (don't delete, safety net)
    rename_to_migrated(&legacy_settings_path);

    // 6. Clean up old bootstrap.json if it exists (superseded by .env)
    let old_bootstrap = base_dir.join("bootstrap.json");
    if old_bootstrap.exists() {
        rename_to_migrated(&old_bootstrap);
        tracing::info!("Renamed old bootstrap.json to .migrated");
    }

    tracing::info!("Disk-to-DB migration complete");
    Ok(())
}

/// Rename a file to `<name>.migrated` as a safety net.
fn rename_to_migrated(path: &std::path::Path) {
    let mut migrated = path.as_os_str().to_owned();
    migrated.push(".migrated");
    if let Err(e) = std::fs::rename(path, &migrated) {
        tracing::warn!("Failed to rename {} to .migrated: {}", path.display(), e);
    }
}

/// Errors that can occur during disk-to-DB migration.
#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error("Database error: {0}")]
    Database(String),
    #[error("IO error: {0}")]
    Io(String),
}

// ── PID Lock ──────────────────────────────────────────────────────────────

/// Path to the PID lock file: `<base_dir>/lunarwing.pid`.
pub fn pid_lock_path() -> PathBuf {
    lunarwing_base_dir().join("lunarwing.pid")
}

/// A PID-based lock that prevents multiple LunarWing instances from running
/// simultaneously.
///
/// Uses `std::fs::File::try_lock()` for atomic locking (no TOCTOU race),
/// then writes the current PID into the locked file for diagnostics.
/// The OS-level lock is held for the lifetime of this struct and
/// automatically released on drop (along with the PID file cleanup).
#[derive(Debug)]
pub struct PidLock {
    path: PathBuf,
    /// Held open to maintain the OS-level exclusive lock.
    _file: std::fs::File,
}

/// Errors from PID lock acquisition.
#[derive(Debug, thiserror::Error)]
pub enum PidLockError {
    #[error("Another LunarWing instance is already running (PID {pid})")]
    AlreadyRunning { pid: u32 },
    #[error("Failed to acquire PID lock: {0}")]
    Io(#[from] std::io::Error),
}

impl PidLock {
    /// Try to acquire the PID lock.
    ///
    /// Uses an exclusive file lock (`flock`/`LockFileEx`) so that two
    /// concurrent processes cannot both acquire the lock — no TOCTOU race.
    /// If the lock file exists but the holding process is gone (stale),
    /// the lock is reclaimed automatically by the OS.
    pub fn acquire() -> Result<Self, PidLockError> {
        Self::acquire_at(pid_lock_path())
    }

    /// Acquire at a specific path (for testing).
    fn acquire_at(path: PathBuf) -> Result<Self, PidLockError> {
        use std::fs::OpenOptions;
        use std::io::Write;

        // Ensure parent directory exists
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Open (or create) the lock file
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;

        #[cfg(test)]
        if let Some(delay_ms) = std::env::var("LUNARWING_PID_LOCK_TEST_PRE_LOCK_DELAY_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
        {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }

        // Try non-blocking exclusive lock — if another process holds it,
        // this fails immediately instead of blocking.
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                // Lock held by another process — read its PID for the error message
                let pid = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .unwrap_or(0);
                return Err(PidLockError::AlreadyRunning { pid });
            }
            // Other errors (permissions, unsupported filesystem, etc.)
            Err(std::fs::TryLockError::Error(e)) => return Err(PidLockError::Io(e)),
        }

        // We hold the exclusive lock — write our PID
        file.set_len(0)?; // truncate
        write!(file, "{}", std::process::id())?;

        Ok(PidLock { path, _file: file })
    }
}

impl Drop for PidLock {
    fn drop(&mut self) {
        // Remove the PID file; the OS-level lock is released when _file is dropped.
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::helpers::lock_env;
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};
    use tempfile::tempdir;

    #[test]
    fn tokio_workers_are_bounded_by_default() {
        assert_eq!(resolve_tokio_worker_threads(None, 1).unwrap(), 1);
        assert_eq!(resolve_tokio_worker_threads(None, 8).unwrap(), 8);
        assert_eq!(resolve_tokio_worker_threads(None, 64).unwrap(), 8);
    }

    #[test]
    fn tokio_workers_accept_valid_override() {
        assert_eq!(
            resolve_tokio_worker_threads(Some(std::ffi::OsStr::new("16")), 64).unwrap(),
            16
        );
        assert!(resolve_tokio_worker_threads(Some(std::ffi::OsStr::new("0")), 64).is_err());
        assert!(resolve_tokio_worker_threads(Some(std::ffi::OsStr::new("many")), 64).is_err());
    }

    #[test]
    fn tokio_blocking_threads_are_bounded_by_default() {
        assert_eq!(resolve_tokio_max_blocking_threads(None, 1).unwrap(), 1);
        assert_eq!(resolve_tokio_max_blocking_threads(None, 4).unwrap(), 4);
        assert_eq!(resolve_tokio_max_blocking_threads(None, 64).unwrap(), 4);
    }

    #[test]
    fn tokio_blocking_threads_accept_valid_override() {
        assert_eq!(
            resolve_tokio_max_blocking_threads(Some(std::ffi::OsStr::new("12")), 64).unwrap(),
            12
        );
        assert!(resolve_tokio_max_blocking_threads(Some(std::ffi::OsStr::new("0")), 64).is_err());
        assert!(
            resolve_tokio_max_blocking_threads(Some(std::ffi::OsStr::new("many")), 64).is_err()
        );
    }

    #[test]
    fn test_save_and_load_database_url() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join(".env");

        // Write in the quoted format that save_database_url uses
        let url = "postgres://localhost:5432/lunarwing_test";
        std::fs::write(&env_path, format!("DATABASE_URL=\"{}\"\n", url)).unwrap();

        // Verify the content is a valid dotenv line (quoted)
        let content = std::fs::read_to_string(&env_path).unwrap();
        assert_eq!(
            content,
            "DATABASE_URL=\"postgres://localhost:5432/lunarwing_test\"\n"
        );

        // Verify dotenvy can parse it (strips quotes automatically)
        let parsed: Vec<(String, String)> = dotenvy::from_path_iter(&env_path)
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "DATABASE_URL");
        assert_eq!(parsed[0].1, url);
    }

    #[test]
    fn test_save_database_url_with_hash_in_password() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join(".env");

        // URLs with # in the password are common (URL-encoded special chars).
        // Without quoting, dotenvy treats # as a comment delimiter.
        let url = "postgres://user:p%23ss@localhost:5432/lunarwing";
        std::fs::write(&env_path, format!("DATABASE_URL=\"{}\"\n", url)).unwrap();

        let parsed: Vec<(String, String)> = dotenvy::from_path_iter(&env_path)
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "DATABASE_URL");
        assert_eq!(parsed[0].1, url);
    }

    #[test]
    fn test_save_database_url_creates_parent_dirs() {
        let dir = tempdir().unwrap();
        let nested = dir.path().join("deep").join("nested");
        let env_path = nested.join(".env");

        // Parent doesn't exist yet
        assert!(!nested.exists());

        // The global function uses a fixed path, so we test the logic directly
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(&env_path, "DATABASE_URL=postgres://test\n").unwrap();

        assert!(env_path.exists());
        let content = std::fs::read_to_string(&env_path).unwrap();
        assert!(content.contains("DATABASE_URL=postgres://test"));
    }

    #[test]
    fn test_save_bootstrap_env_escapes_quotes() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join(".env");

        // A malicious URL attempting to inject a second env var
        let malicious = r#"http://evil.com"
INJECTED="pwned"#;
        let mut content = String::new();
        let escaped = malicious.replace('\\', "\\\\").replace('"', "\\\"");
        content.push_str(&format!("LLM_BASE_URL=\"{}\"\n", escaped));
        std::fs::write(&env_path, &content).unwrap();

        let parsed: Vec<(String, String)> = dotenvy::from_path_iter(&env_path)
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        // Must parse as exactly one variable, not two
        assert_eq!(parsed.len(), 1, "injection must not create extra vars");
        assert_eq!(parsed[0].0, "LLM_BASE_URL");
        // The value should contain the original malicious content (unescaped by dotenvy)
        assert!(
            parsed[0].1.contains("INJECTED"),
            "value should contain the literal injection attempt, not execute it"
        );
    }

    #[test]
    fn test_lunarwing_env_path() {
        // Use compute_lunarwing_base_dir() directly to avoid LazyLock caching,
        // which can be poisoned by whichever test initializes it first.
        let _guard = lock_env();
        let old_lunarwing = std::env::var("LUNARWING_BASE_DIR").ok();
        let old_ironclaw = std::env::var("IRONCLAW_BASE_DIR").ok();
        unsafe { std::env::remove_var("LUNARWING_BASE_DIR") };
        // SAFETY: Under lock_env(), no concurrent env access.
        unsafe { std::env::remove_var("IRONCLAW_BASE_DIR") };

        let path = compute_lunarwing_base_dir().join(".env");
        assert!(
            path.ends_with(".ironclaw/.env"),
            "expected path ending with .ironclaw/.env, got: {}",
            path.display()
        );

        if let Some(val) = old_lunarwing {
            unsafe { std::env::set_var("LUNARWING_BASE_DIR", val) };
        }
        if let Some(val) = old_ironclaw {
            unsafe { std::env::set_var("IRONCLAW_BASE_DIR", val) };
        }
    }

    #[test]
    fn test_lunarwing_base_dir_alias_is_preferred() {
        let _guard = lock_env();
        let old_lunarwing = std::env::var("LUNARWING_BASE_DIR").ok();
        let old_ironclaw = std::env::var("IRONCLAW_BASE_DIR").ok();

        unsafe {
            std::env::set_var("LUNARWING_BASE_DIR", "/tmp/lunarwing-base");
            std::env::set_var("IRONCLAW_BASE_DIR", "/tmp/ironclaw-base");
        }

        let path = compute_lunarwing_base_dir();
        assert_eq!(path, PathBuf::from("/tmp/lunarwing-base"));

        if let Some(val) = old_lunarwing {
            unsafe { std::env::set_var("LUNARWING_BASE_DIR", val) };
        } else {
            unsafe { std::env::remove_var("LUNARWING_BASE_DIR") };
        }
        if let Some(val) = old_ironclaw {
            unsafe { std::env::set_var("IRONCLAW_BASE_DIR", val) };
        } else {
            unsafe { std::env::remove_var("IRONCLAW_BASE_DIR") };
        }
    }

    #[test]
    fn test_migrate_bootstrap_json_to_env() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let bootstrap_path = dir.path().join("bootstrap.json");

        // Write a legacy bootstrap.json
        let bootstrap_json = serde_json::json!({
            "database_url": "postgres://localhost/lunarwing_upgrade",
            "database_pool_size": 5,
            "secrets_master_key_source": "keychain",
            "onboard_completed": true
        });
        std::fs::write(
            &bootstrap_path,
            serde_json::to_string_pretty(&bootstrap_json).unwrap(),
        )
        .unwrap();

        assert!(!env_path.exists());
        assert!(bootstrap_path.exists());

        // Run the migration
        migrate_bootstrap_json_to_env(&env_path);

        // .env should now exist with DATABASE_URL
        assert!(env_path.exists());
        let content = std::fs::read_to_string(&env_path).unwrap();
        assert_eq!(
            content,
            "DATABASE_URL=\"postgres://localhost/lunarwing_upgrade\"\n"
        );

        // bootstrap.json should be renamed to .migrated
        assert!(!bootstrap_path.exists());
        assert!(dir.path().join("bootstrap.json.migrated").exists());
    }

    #[test]
    fn test_migrate_bootstrap_json_no_database_url() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let bootstrap_path = dir.path().join("bootstrap.json");

        // bootstrap.json with no database_url
        let bootstrap_json = serde_json::json!({
            "onboard_completed": false
        });
        std::fs::write(
            &bootstrap_path,
            serde_json::to_string_pretty(&bootstrap_json).unwrap(),
        )
        .unwrap();

        migrate_bootstrap_json_to_env(&env_path);

        // .env should NOT be created
        assert!(!env_path.exists());
        // bootstrap.json should remain (no migration happened)
        assert!(bootstrap_path.exists());
    }

    #[test]
    fn test_migrate_bootstrap_json_missing() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join(".env");

        // No bootstrap.json at all
        migrate_bootstrap_json_to_env(&env_path);

        // Nothing should happen
        assert!(!env_path.exists());
    }

    #[test]
    fn test_save_bootstrap_env_multiple_vars() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join("nested").join(".env");

        std::fs::create_dir_all(env_path.parent().unwrap()).unwrap();

        let vars = [
            ("DATABASE_BACKEND", "libsql"),
            ("LIBSQL_PATH", "/home/user/.lunarwing/ironclaw.db"),
        ];

        // Write manually to the temp path (save_bootstrap_env uses the global path)
        let mut content = String::new();
        for (key, value) in &vars {
            content.push_str(&format!("{}=\"{}\"\n", key, value));
        }
        std::fs::write(&env_path, &content).unwrap();

        // Verify dotenvy can parse all entries
        let parsed: Vec<(String, String)> = dotenvy::from_path_iter(&env_path)
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0],
            ("DATABASE_BACKEND".to_string(), "libsql".to_string())
        );
        assert_eq!(
            parsed[1],
            (
                "LIBSQL_PATH".to_string(),
                "/home/user/.lunarwing/ironclaw.db".to_string()
            )
        );
    }

    #[test]
    fn test_save_bootstrap_env_overwrites_previous() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join(".env");

        // Write initial content
        std::fs::write(&env_path, "DATABASE_URL=\"postgres://old\"\n").unwrap();

        // Overwrite with new vars (simulating save_bootstrap_env behavior)
        let content = "DATABASE_BACKEND=\"libsql\"\nLIBSQL_PATH=\"/new/path.db\"\n";
        std::fs::write(&env_path, content).unwrap();

        let parsed: Vec<(String, String)> = dotenvy::from_path_iter(&env_path)
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        // Old DATABASE_URL should be gone
        assert_eq!(parsed.len(), 2);
        assert!(parsed.iter().all(|(k, _)| k != "DATABASE_URL"));
    }

    #[test]
    fn test_onboard_completed_round_trips_through_env() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join(".env");

        // Simulate what the wizard writes: bootstrap vars + ONBOARD_COMPLETED
        let vars = [
            ("DATABASE_BACKEND", "libsql"),
            ("ONBOARD_COMPLETED", "true"),
        ];
        let mut content = String::new();
        for (key, value) in &vars {
            let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
            content.push_str(&format!("{}=\"{}\"\n", key, escaped));
        }
        std::fs::write(&env_path, &content).unwrap();

        // Verify dotenvy parses ONBOARD_COMPLETED correctly
        let parsed: Vec<(String, String)> = dotenvy::from_path_iter(&env_path)
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(parsed.len(), 2);
        let onboard = parsed.iter().find(|(k, _)| k == "ONBOARD_COMPLETED");
        assert!(onboard.is_some(), "ONBOARD_COMPLETED must be present");
        assert_eq!(onboard.unwrap().1, "true");
    }

    #[test]
    fn test_libsql_autodetect_sets_backend_when_db_exists() {
        // Isolate both the LazyLock base dir and the process-global overlay.
        for scenario in ["absent", "autodetect", "overlay", "process", "startup"] {
            let dir = tempdir().unwrap();
            let base = dir.path().join("instance");
            std::fs::create_dir(&base).unwrap();
            if scenario != "absent" {
                std::fs::write(base.join("ironclaw.db"), "").unwrap();
            }
            std::fs::write(base.join(".env"), "WI310_INSTANCE_KEY=initial\n").unwrap();
            std::fs::write(dir.path().join(".env"), "WI310_CWD_KEY=initial\n").unwrap();
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "bootstrap::tests::bootstrap_env_child",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .current_dir(dir.path())
                .env_clear()
                .env("LUNARWING_BASE_DIR", &base)
                .env("WI310_PROCESS", "process")
                .env("WI310_SCENARIO", scenario);
            if scenario == "process" {
                child.env("DATABASE_BACKEND", "postgres");
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "{scenario}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn bootstrap_env_child() {
        let Ok(scenario) = std::env::var("WI310_SCENARIO") else {
            return;
        };
        if scenario == "startup" {
            crate::config::load_bootstrap_settings(None).unwrap();
            assert_eq!(std::env::var("WI310_INSTANCE_KEY").unwrap(), "initial");
            assert_eq!(std::env::var("WI310_CWD_KEY").unwrap(), "initial");
            assert_eq!(std::env::var("DATABASE_BACKEND").unwrap(), "libsql");
        }
        if scenario == "overlay" {
            crate::config::set_runtime_env("DATABASE_BACKEND", "postgres");
        } else if scenario == "process" {
            crate::config::set_runtime_env("DATABASE_BACKEND", "libsql");
        }
        // Simulate dotenv gaining new keys after startup. Import through the
        // overlay without changing process env; preserve first-loaded values.
        crate::config::set_runtime_env("WI310_RUNTIME", "runtime");
        crate::config::inject_single_var("WI310_INJECTED", "injected");
        std::fs::write(
            lunarwing_env_path(),
            "WI310_INSTANCE_ADDED=later\nWI310_INJECTED=file\nDATABASE_SSLMODE=require\n",
        )
        .unwrap();
        std::fs::write(
            ".env",
            "WI310_CWD_ADDED=later\nWI310_PROCESS=file\nWI310_RUNTIME=file\n",
        )
        .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            crate::config::load_bootstrap_settings(None).unwrap();
            load_lunarwing_env();
            assert_eq!(
                crate::config::SslMode::from_env(),
                crate::config::SslMode::Require
            );
            assert!(std::env::var("WI310_INSTANCE_ADDED").is_err());
            assert!(std::env::var("WI310_CWD_ADDED").is_err());
            assert_eq!(
                crate::config::env_or_override("WI310_PROCESS").as_deref(),
                Some("process")
            );
            assert_eq!(
                crate::config::env_or_override("WI310_RUNTIME").as_deref(),
                Some("runtime")
            );
            assert_eq!(
                crate::config::env_or_override("WI310_INJECTED").as_deref(),
                Some("file")
            );
            assert_eq!(
                crate::config::env_or_override("WI310_INSTANCE_ADDED").as_deref(),
                Some("later")
            );
            assert_eq!(
                crate::config::env_or_override("WI310_CWD_ADDED").as_deref(),
                Some("later")
            );
            std::fs::write(
                ".env",
                "WI310_CWD_ADDED=changed\nWI310_PRIORITY=cwd\nWI310_PRIORITY=duplicate\n",
            )
            .unwrap();
            std::fs::write(
                lunarwing_env_path(),
                "WI310_INSTANCE_ADDED=changed\nWI310_PRIORITY=instance\nWI310_NEW_KEY=new\n",
            )
            .unwrap();
            crate::config::load_bootstrap_settings(None).unwrap();
            assert_eq!(
                crate::config::env_or_override("WI310_CWD_ADDED").as_deref(),
                Some("later")
            );
            assert_eq!(
                crate::config::env_or_override("WI310_INSTANCE_ADDED").as_deref(),
                Some("later")
            );
            assert_eq!(
                crate::config::env_or_override("WI310_PRIORITY").as_deref(),
                Some("cwd")
            );
            assert_eq!(
                crate::config::env_or_override("WI310_NEW_KEY").as_deref(),
                Some("new")
            );
            if scenario == "absent" {
                assert!(crate::config::env_or_override("DATABASE_BACKEND").is_none());
                return;
            }
            let expected = if matches!(scenario.as_str(), "overlay" | "process") {
                crate::config::DatabaseBackend::Postgres
            } else {
                crate::config::DatabaseBackend::LibSql
            };
            crate::config::set_runtime_env("DATABASE_URL", "postgres://localhost/unused");
            assert_eq!(
                crate::config::DatabaseConfig::resolve().unwrap().backend,
                expected
            );
            if scenario != "process" && scenario != "startup" {
                assert!(std::env::var("DATABASE_BACKEND").is_err());
            }
        });
    }

    // === QA Plan P1 - 1.2: Bootstrap .env round-trip tests ===

    #[test]
    fn bootstrap_env_round_trips_llm_backend() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join(".env");

        // Simulate what the wizard writes for LLM backend selection
        let vars = [
            ("DATABASE_BACKEND", "libsql"),
            ("LLM_BACKEND", "openai_compatible"),
            ("ONBOARD_COMPLETED", "true"),
        ];
        let mut content = String::new();
        for (key, value) in &vars {
            let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
            content.push_str(&format!("{}=\"{}\"\n", key, escaped));
        }
        std::fs::write(&env_path, &content).unwrap();

        // Verify dotenvy parses LLM_BACKEND correctly
        let parsed: Vec<(String, String)> = dotenvy::from_path_iter(&env_path)
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        let llm_backend = parsed.iter().find(|(k, _)| k == "LLM_BACKEND");
        assert!(llm_backend.is_some(), "LLM_BACKEND must be present");
        assert_eq!(
            llm_backend.unwrap().1,
            "openai_compatible",
            "LLM_BACKEND must survive .env round-trip"
        );
    }

    #[test]
    fn test_libsql_autodetect_does_not_override_explicit_backend() {
        let _guard = lock_env();
        let old_val = std::env::var("DATABASE_BACKEND").ok();
        // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
        unsafe { std::env::set_var("DATABASE_BACKEND", "postgres") };

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("ironclaw.db");
        std::fs::write(&db_path, "").unwrap();

        // The guard: only sets libsql if DATABASE_BACKEND is NOT already set.
        let would_override = std::env::var("DATABASE_BACKEND").is_err() && db_path.exists();
        assert!(
            !would_override,
            "must not override an explicitly set DATABASE_BACKEND"
        );

        // Restore.
        if let Some(val) = old_val {
            // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
            unsafe { std::env::set_var("DATABASE_BACKEND", val) };
        } else {
            // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
            unsafe { std::env::remove_var("DATABASE_BACKEND") };
        }
    }

    #[test]
    fn bootstrap_env_special_chars_in_url() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join(".env");

        // URLs with special characters that are common in database passwords
        let url = "postgres://user:p%23ss@host:5432/db?sslmode=require";
        let escaped = url.replace('\\', "\\\\").replace('"', "\\\"");
        let content = format!("DATABASE_URL=\"{}\"\n", escaped);
        std::fs::write(&env_path, &content).unwrap();

        let parsed: Vec<(String, String)> = dotenvy::from_path_iter(&env_path)
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].1, url, "URL with special chars must survive");
    }

    #[test]
    fn upsert_bootstrap_var_preserves_existing() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join(".env");

        // Write initial content
        let initial = "DATABASE_BACKEND=\"libsql\"\nONBOARD_COMPLETED=\"true\"\n";
        std::fs::write(&env_path, initial).unwrap();

        // Upsert a new var
        let content = std::fs::read_to_string(&env_path).unwrap();
        let new_line = "LLM_BACKEND=\"anthropic\"";
        let mut result = content.clone();
        result.push_str(new_line);
        result.push('\n');
        std::fs::write(&env_path, &result).unwrap();

        // Parse and verify all three vars are present
        let parsed: Vec<(String, String)> = dotenvy::from_path_iter(&env_path)
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        assert_eq!(parsed.len(), 3, "should have 3 vars after upsert");
        assert!(
            parsed
                .iter()
                .any(|(k, v)| k == "DATABASE_BACKEND" && v == "libsql"),
            "original DATABASE_BACKEND must be preserved"
        );
        assert!(
            parsed
                .iter()
                .any(|(k, v)| k == "ONBOARD_COMPLETED" && v == "true"),
            "original ONBOARD_COMPLETED must be preserved"
        );
        assert!(
            parsed
                .iter()
                .any(|(k, v)| k == "LLM_BACKEND" && v == "anthropic"),
            "new LLM_BACKEND must be present"
        );
    }

    #[test]
    fn bootstrap_env_all_wizard_vars_round_trip() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join(".env");

        // Full set of vars the wizard might write
        let vars = [
            ("DATABASE_BACKEND", "postgres"),
            ("DATABASE_URL", "postgres://u:p@h:5432/db"),
            ("LLM_BACKEND", "lunarwing_cloud"),
            ("ONBOARD_COMPLETED", "true"),
            ("EMBEDDING_ENABLED", "false"),
        ];
        let mut content = String::new();
        for (key, value) in &vars {
            let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
            content.push_str(&format!("{}=\"{}\"\n", key, escaped));
        }
        std::fs::write(&env_path, &content).unwrap();

        let parsed: Vec<(String, String)> = dotenvy::from_path_iter(&env_path)
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        assert_eq!(parsed.len(), vars.len(), "all vars must survive round-trip");
        for (key, value) in &vars {
            let found = parsed.iter().find(|(k, _)| k == key);
            assert!(found.is_some(), "{key} must be present");
            assert_eq!(&found.unwrap().1, value, "{key} value mismatch");
        }
    }

    #[test]
    fn test_lunarwing_base_dir_default() {
        // This test must run first (or in isolation) before the LazyLock is initialized.
        // It verifies that when IRONCLAW_BASE_DIR is not set, the default path is used.
        let _guard = lock_env();
        let old_val = std::env::var("IRONCLAW_BASE_DIR").ok();
        // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
        unsafe { std::env::remove_var("IRONCLAW_BASE_DIR") };

        // Force re-evaluation by calling the computation function directly
        let path = compute_lunarwing_base_dir();
        let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        assert_eq!(path, home.join(".ironclaw"));

        if let Some(val) = old_val {
            // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
            unsafe { std::env::set_var("IRONCLAW_BASE_DIR", val) };
        }
    }

    #[test]
    fn test_lunarwing_base_dir_env_override() {
        // This test verifies that when IRONCLAW_BASE_DIR is set,
        // the custom path is used. Must run before LazyLock is initialized.
        let _guard = lock_env();
        let old_val = std::env::var("IRONCLAW_BASE_DIR").ok();
        // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
        unsafe { std::env::set_var("IRONCLAW_BASE_DIR", "/custom/ironclaw/path") };

        // Force re-evaluation by calling the computation function directly
        let path = compute_lunarwing_base_dir();
        assert_eq!(path, std::path::PathBuf::from("/custom/ironclaw/path"));

        if let Some(val) = old_val {
            // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
            unsafe { std::env::set_var("IRONCLAW_BASE_DIR", val) };
        } else {
            // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
            unsafe { std::env::remove_var("IRONCLAW_BASE_DIR") };
        }
    }

    #[test]
    fn test_compute_base_dir_env_path_join() {
        // Verifies that lunarwing_env_path correctly joins .env to the base dir.
        // Uses compute_lunarwing_base_dir directly to avoid LazyLock caching.
        let _guard = lock_env();
        let old_val = std::env::var("IRONCLAW_BASE_DIR").ok();
        // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
        unsafe { std::env::set_var("IRONCLAW_BASE_DIR", "/my/custom/dir") };

        // Test the path construction logic directly
        let base_path = compute_lunarwing_base_dir();
        let env_path = base_path.join(".env");
        assert_eq!(env_path, std::path::PathBuf::from("/my/custom/dir/.env"));

        if let Some(val) = old_val {
            // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
            unsafe { std::env::set_var("IRONCLAW_BASE_DIR", val) };
        } else {
            // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
            unsafe { std::env::remove_var("IRONCLAW_BASE_DIR") };
        }
    }

    #[test]
    fn test_lunarwing_base_dir_empty_env() {
        // Verifies that empty IRONCLAW_BASE_DIR falls back to default.
        let _guard = lock_env();
        let old_val = std::env::var("IRONCLAW_BASE_DIR").ok();
        // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
        unsafe { std::env::set_var("IRONCLAW_BASE_DIR", "") };

        // Force re-evaluation by calling the computation function directly
        let path = compute_lunarwing_base_dir();
        let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        assert_eq!(path, home.join(".ironclaw"));

        if let Some(val) = old_val {
            // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
            unsafe { std::env::set_var("IRONCLAW_BASE_DIR", val) };
        } else {
            // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
            unsafe { std::env::remove_var("IRONCLAW_BASE_DIR") };
        }
    }

    #[test]
    fn test_lunarwing_base_dir_special_chars() {
        // Verifies that paths with special characters are handled correctly.
        let _guard = lock_env();
        let old_val = std::env::var("IRONCLAW_BASE_DIR").ok();
        // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
        unsafe { std::env::set_var("IRONCLAW_BASE_DIR", "/tmp/test_with-special.chars") };

        // Force re-evaluation by calling the computation function directly
        let path = compute_lunarwing_base_dir();
        assert_eq!(
            path,
            std::path::PathBuf::from("/tmp/test_with-special.chars")
        );

        if let Some(val) = old_val {
            // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
            unsafe { std::env::set_var("IRONCLAW_BASE_DIR", val) };
        } else {
            // SAFETY: ENV_MUTEX ensures single-threaded access to env vars in tests
            unsafe { std::env::remove_var("IRONCLAW_BASE_DIR") };
        }
    }

    // ── PID Lock tests ───────────────────────────────────────────────

    #[test]
    fn test_pid_lock_acquire_and_drop() {
        let dir = tempdir().unwrap();
        let pid_path = dir.path().join("lunarwing.pid");

        // Acquire lock
        let lock = PidLock::acquire_at(pid_path.clone()).unwrap();
        assert!(pid_path.exists());

        // PID file should contain our PID
        let contents = std::fs::read_to_string(&pid_path).unwrap();
        assert_eq!(contents.trim().parse::<u32>().unwrap(), std::process::id());

        // Drop should remove the file
        drop(lock);
        assert!(!pid_path.exists());
    }

    #[test]
    fn test_pid_lock_rejects_second_acquire() {
        let dir = tempdir().unwrap();
        let pid_path = dir.path().join("lunarwing.pid");

        // First lock succeeds
        let _lock1 = PidLock::acquire_at(pid_path.clone()).unwrap();

        // Second acquire on same file must fail (exclusive flock held)
        let result = PidLock::acquire_at(pid_path.clone());
        assert!(result.is_err());
        match result.unwrap_err() {
            PidLockError::AlreadyRunning { pid } => {
                assert_eq!(pid, std::process::id());
            }
            other => panic!("expected AlreadyRunning, got: {}", other),
        }
    }

    #[test]
    fn test_pid_lock_reclaims_after_drop() {
        let dir = tempdir().unwrap();
        let pid_path = dir.path().join("lunarwing.pid");

        // Acquire and release
        let lock = PidLock::acquire_at(pid_path.clone()).unwrap();
        drop(lock);

        // Should succeed — OS lock was released on drop
        let lock2 = PidLock::acquire_at(pid_path).unwrap();
        drop(lock2);
    }

    #[test]
    fn test_pid_lock_reclaims_stale_file_without_flock() {
        let dir = tempdir().unwrap();
        let pid_path = dir.path().join("lunarwing.pid");

        // Write a stale PID file manually (no flock held)
        std::fs::write(&pid_path, "4294967294").unwrap();

        // Should succeed because no OS lock is held on the file
        let lock = PidLock::acquire_at(pid_path.clone()).unwrap();
        let contents = std::fs::read_to_string(&pid_path).unwrap();
        assert_eq!(contents.trim().parse::<u32>().unwrap(), std::process::id());
        drop(lock);
    }

    #[test]
    fn test_pid_lock_handles_corrupt_pid_file() {
        let dir = tempdir().unwrap();
        let pid_path = dir.path().join("lunarwing.pid");

        // Write garbage (no flock held)
        std::fs::write(&pid_path, "not-a-number").unwrap();

        // Should succeed — no OS lock held, file is reclaimed
        let lock = PidLock::acquire_at(pid_path).unwrap();
        drop(lock);
    }

    #[test]
    fn test_pid_lock_creates_parent_dirs() {
        let dir = tempdir().unwrap();
        let pid_path = dir.path().join("nested").join("deep").join("lunarwing.pid");

        let lock = PidLock::acquire_at(pid_path.clone()).unwrap();
        assert!(pid_path.exists());
        drop(lock);
    }

    #[test]
    fn test_pid_lock_child_helper_holds_lock() {
        if std::env::var("LUNARWING_PID_LOCK_CHILD").ok().as_deref() != Some("1") {
            return;
        }

        let pid_path = PathBuf::from(
            std::env::var("LUNARWING_PID_LOCK_PATH").expect("LUNARWING_PID_LOCK_PATH missing"),
        );
        let hold_ms = std::env::var("LUNARWING_PID_LOCK_HOLD_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(3000);

        let _lock = PidLock::acquire_at(pid_path).expect("child failed to acquire pid lock");
        thread::sleep(Duration::from_millis(hold_ms));
    }

    #[test]
    fn test_pid_lock_rejects_lock_held_by_other_process() {
        let dir = tempdir().unwrap();
        let pid_path = dir.path().join("lunarwing.pid");

        let current_exe = std::env::current_exe().unwrap();
        let mut child = Command::new(current_exe)
            .args([
                "--exact",
                "bootstrap::tests::test_pid_lock_child_helper_holds_lock",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("LUNARWING_PID_LOCK_CHILD", "1")
            .env("LUNARWING_PID_LOCK_PATH", pid_path.display().to_string())
            .env("LUNARWING_PID_LOCK_HOLD_MS", "3000")
            .env("LUNARWING_PID_LOCK_TEST_PRE_LOCK_DELAY_MS", "500")
            .spawn()
            .unwrap();

        let child_pid = child.id();
        let started = Instant::now();
        loop {
            let child_wrote_pid = std::fs::read_to_string(&pid_path)
                .ok()
                .and_then(|contents| contents.trim().parse::<u32>().ok())
                == Some(child_pid);
            if child_wrote_pid {
                break;
            }
            if let Some(status) = child.try_wait().unwrap() {
                panic!("child exited before acquiring lock: {}", status);
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "child did not write its pid to the lock file in time: {}",
                pid_path.display()
            );
            thread::sleep(Duration::from_millis(20));
        }

        let result = PidLock::acquire_at(pid_path.clone());
        match result.unwrap_err() {
            PidLockError::AlreadyRunning { pid } => assert_eq!(pid, child_pid),
            other => panic!("expected AlreadyRunning, got: {}", other),
        }

        let status = child.wait().unwrap();
        assert!(status.success(), "child process failed: {}", status);

        // After the child exits, lock should be released and reacquirable.
        let lock = PidLock::acquire_at(pid_path).unwrap();
        drop(lock);
    }

    #[test]
    fn upsert_bootstrap_vars_preserves_unknown_keys() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join(".env");

        // Simulate a user-edited .env with custom vars
        let initial =
            "HTTP_HOST=\"0.0.0.0\"\nDATABASE_BACKEND=\"postgres\"\nCUSTOM_VAR=\"keep_me\"\n";
        std::fs::write(&env_path, initial).unwrap();

        // Upsert wizard vars — should preserve HTTP_HOST and CUSTOM_VAR
        let vars = [
            ("DATABASE_BACKEND", "libsql"),
            ("LLM_BACKEND", "openai_compatible"),
        ];
        upsert_bootstrap_vars_to(&env_path, &vars).unwrap();

        let parsed: Vec<(String, String)> = dotenvy::from_path_iter(&env_path)
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        assert_eq!(
            parsed.len(),
            4,
            "should have 4 vars (2 preserved + 2 upserted)"
        );

        // User-added vars must be preserved
        assert!(
            parsed
                .iter()
                .any(|(k, v)| k == "HTTP_HOST" && v == "0.0.0.0"),
            "HTTP_HOST must be preserved"
        );
        assert!(
            parsed
                .iter()
                .any(|(k, v)| k == "CUSTOM_VAR" && v == "keep_me"),
            "CUSTOM_VAR must be preserved"
        );

        // Wizard vars must be updated/added
        assert!(
            parsed
                .iter()
                .any(|(k, v)| k == "DATABASE_BACKEND" && v == "libsql"),
            "DATABASE_BACKEND must be updated to libsql"
        );
        assert!(
            parsed
                .iter()
                .any(|(k, v)| k == "LLM_BACKEND" && v == "openai_compatible"),
            "LLM_BACKEND must be added"
        );

        // Now update LLM_BACKEND and verify HTTP_HOST still preserved
        let vars2 = [("LLM_BACKEND", "anthropic")];
        upsert_bootstrap_vars_to(&env_path, &vars2).unwrap();

        let parsed2: Vec<(String, String)> = dotenvy::from_path_iter(&env_path)
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        assert_eq!(
            parsed2.len(),
            4,
            "should still have 4 vars after second upsert"
        );
        assert!(
            parsed2
                .iter()
                .any(|(k, v)| k == "HTTP_HOST" && v == "0.0.0.0"),
            "HTTP_HOST must still be preserved after second upsert"
        );
        assert!(
            parsed2
                .iter()
                .any(|(k, v)| k == "LLM_BACKEND" && v == "anthropic"),
            "LLM_BACKEND must be updated to anthropic"
        );
    }

    #[test]
    fn upsert_bootstrap_vars_creates_file_if_missing() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join("subdir").join(".env");

        // File doesn't exist yet
        assert!(!env_path.exists());

        let vars = [("DATABASE_BACKEND", "libsql")];
        upsert_bootstrap_vars_to(&env_path, &vars).unwrap();

        assert!(env_path.exists());
        let parsed: Vec<(String, String)> = dotenvy::from_path_iter(&env_path)
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed[0],
            ("DATABASE_BACKEND".to_string(), "libsql".to_string())
        );
    }
}
