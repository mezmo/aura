//! Session-store configuration: which cross-instance session-state backend the
//! server uses and how to reach it (when not in-memory).
//!
//! Configured **only via environment variables** — never in agent TOML files.
//! TOML configs are per-agent; session store is per-server.
//!
//! See `docs/design/session-storage.md` §8.
//!
//! | Env var                                   | Meaning                                                   |
//! | ----------------------------------------- | --------------------------------------------------------- |
//! | `AURA_SESSION_STORE`                       | backend: `memory` (default), `redis`, `file`, or `sqlite` |
//! | `AURA_SESSION_STORE_URL`                  | `redis://` / `rediss://` (Valkey ok; `redis`)             |
//! | `AURA_SESSION_STORE_PATH`                 | store root directory (`file`; required)                   |
//! | `AURA_SESSION_STORE_SQLITE_PATH`          | `sqlite` database file (`sqlite`; required)               |
//! | `AURA_SESSION_STORE_PREFIX`               | key/topic namespace (default `aura`)                      |
//! | `AURA_SESSION_STORE_CONNECT_TIMEOUT_SECS` | connection timeout (default 5)                            |
//! | `AURA_SESSION_STORE_TASK_TTL_SECS`        | A2A task TTL, 0 = no expiry (default 86400)               |
//! | `AURA_SESSION_STORE_SKILLS_TTL_SECS`      | skill-invocation TTL, 0 = no expiry (default 86400)       |

use crate::error::ConfigError;
use std::fmt;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::time::Duration;

/// The session-state backend implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum SessionStoreBackend {
    /// Process-local state.
    #[default]
    Memory,
    /// Redis/Valkey-backed shared state.
    Redis,
    /// File-backed approvals under a root directory.
    File,
    /// SQLite-backed session journals over a database file.
    Sqlite,
}

impl fmt::Display for SessionStoreBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            SessionStoreBackend::Memory => "memory",
            SessionStoreBackend::Redis => "redis",
            SessionStoreBackend::File => "file",
            SessionStoreBackend::Sqlite => "sqlite",
        };
        write!(f, "{s}")
    }
}

impl std::str::FromStr for SessionStoreBackend {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "memory" => Ok(SessionStoreBackend::Memory),
            "redis" | "valkey" => Ok(SessionStoreBackend::Redis),
            "file" => Ok(SessionStoreBackend::File),
            "sqlite" => Ok(SessionStoreBackend::Sqlite),
            other => Err(ConfigError::Validation(format!(
                "unknown session store backend '{other}' (expected 'memory', 'redis', 'file', or 'sqlite')"
            ))),
        }
    }
}

/// The effective session-store configuration for one server deployment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SessionStoreConfig {
    /// Process-local state.
    #[default]
    Memory,
    /// Redis/Valkey-backed shared state.
    Redis(RedisSessionStoreConfig),
    /// Restart-durable approvals under a root directory.
    File(FileSessionStoreConfig),
    /// SQLite-backed session journals.
    Sqlite(SqliteSessionStoreConfig),
}

/// Connection settings for the Redis/Valkey backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedisSessionStoreConfig {
    /// Backend connection URL (`redis://` or `rediss://`; Valkey compatible).
    pub url: String,
    /// Key/topic namespace.
    pub key_prefix: String,
    /// Backend connection timeout.
    pub connect_timeout: Duration,
    /// A2A task record TTL in seconds.
    pub task_ttl_secs: Option<NonZeroU64>,
    /// Per-session skill-invocation TTL in seconds.
    pub skills_ttl_secs: Option<NonZeroU64>,
}

/// Settings for the file-backed session store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSessionStoreConfig {
    /// Root directory holding the approval, decision, and skill-log files.
    pub path: String,
    /// Per-session skill-invocation TTL in seconds.
    pub skills_ttl_secs: Option<NonZeroU64>,
}

/// Settings for the SQLite-backed session store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteSessionStoreConfig {
    /// SQLite database file path.
    pub path: PathBuf,
}

const DEFAULT_KEY_PREFIX: &str = "aura";
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_TASK_TTL_SECS: u64 = 86_400;
const DEFAULT_SKILLS_TTL_SECS: u64 = 86_400;

impl SessionStoreConfig {
    /// Build the deployment's session-store configuration from the
    /// `AURA_SESSION_STORE*` environment variables, defaulting to in-memory
    /// when unset. Backend-specific vars are only read (and only required)
    /// when their backend is selected: the URL for `redis`, the path for
    /// `file`, and the database path for `sqlite`.
    pub fn from_env() -> Result<Self, ConfigError> {
        let backend = env_var("AURA_SESSION_STORE")
            .map(|raw| raw.parse())
            .transpose()?
            .unwrap_or_default();
        match backend {
            SessionStoreBackend::Memory => Ok(Self::Memory),
            SessionStoreBackend::Redis => Ok(Self::Redis(RedisSessionStoreConfig::from_env()?)),
            SessionStoreBackend::File => Ok(Self::File(FileSessionStoreConfig::from_env()?)),
            SessionStoreBackend::Sqlite => Ok(Self::Sqlite(SqliteSessionStoreConfig::from_env()?)),
        }
    }

    /// The backend tag for this configuration.
    #[must_use]
    pub fn backend(&self) -> SessionStoreBackend {
        match self {
            Self::Memory => SessionStoreBackend::Memory,
            Self::Redis(_) => SessionStoreBackend::Redis,
            Self::File(_) => SessionStoreBackend::File,
            Self::Sqlite(_) => SessionStoreBackend::Sqlite,
        }
    }
}

impl RedisSessionStoreConfig {
    /// Read the Redis connection settings from the environment. The URL is
    /// required; everything else falls back to its default. A TTL of `0`
    /// disables task expiry.
    fn from_env() -> Result<Self, ConfigError> {
        let url = env_var("AURA_SESSION_STORE_URL").ok_or_else(|| {
            ConfigError::Validation(
                "AURA_SESSION_STORE=redis requires AURA_SESSION_STORE_URL".to_string(),
            )
        })?;
        Ok(Self {
            url,
            key_prefix: env_var("AURA_SESSION_STORE_PREFIX")
                .unwrap_or_else(|| DEFAULT_KEY_PREFIX.to_string()),
            connect_timeout: env_var_u64("AURA_SESSION_STORE_CONNECT_TIMEOUT_SECS")?
                .map_or(DEFAULT_CONNECT_TIMEOUT, Duration::from_secs),
            task_ttl_secs: NonZeroU64::new(
                env_var_u64("AURA_SESSION_STORE_TASK_TTL_SECS")?.unwrap_or(DEFAULT_TASK_TTL_SECS),
            ),
            skills_ttl_secs: NonZeroU64::new(
                env_var_u64("AURA_SESSION_STORE_SKILLS_TTL_SECS")?
                    .unwrap_or(DEFAULT_SKILLS_TTL_SECS),
            ),
        })
    }
}

impl FileSessionStoreConfig {
    /// Read the file store's root directory and skill-log TTL from the
    /// environment. The path is required.
    fn from_env() -> Result<Self, ConfigError> {
        let path = env_var("AURA_SESSION_STORE_PATH").ok_or_else(|| {
            ConfigError::Validation(
                "AURA_SESSION_STORE=file requires AURA_SESSION_STORE_PATH".to_string(),
            )
        })?;
        Ok(Self {
            path,
            skills_ttl_secs: NonZeroU64::new(
                env_var_u64("AURA_SESSION_STORE_SKILLS_TTL_SECS")?
                    .unwrap_or(DEFAULT_SKILLS_TTL_SECS),
            ),
        })
    }
}

impl SqliteSessionStoreConfig {
    /// Read the SQLite database path from the environment. The path is
    /// required; `:memory:` selects a volatile database.
    fn from_env() -> Result<Self, ConfigError> {
        let path = env_var("AURA_SESSION_STORE_SQLITE_PATH").ok_or_else(|| {
            ConfigError::Validation(
                "AURA_SESSION_STORE=sqlite requires AURA_SESSION_STORE_SQLITE_PATH".to_string(),
            )
        })?;
        Ok(Self { path: path.into() })
    }
}

/// Read an env var, treating unset and empty as absent.
fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn env_var_u64(name: &str) -> Result<Option<u64>, ConfigError> {
    env_var(name)
        .map(|v| {
            v.trim().parse::<u64>().map_err(|_| {
                ConfigError::Validation(format!("{name} must be a non-negative integer, got '{v}'"))
            })
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env_lock;

    fn clear_env() {
        for var in [
            "AURA_SESSION_STORE",
            "AURA_SESSION_STORE_URL",
            "AURA_SESSION_STORE_PATH",
            "AURA_SESSION_STORE_SQLITE_PATH",
            "AURA_SESSION_STORE_PREFIX",
            "AURA_SESSION_STORE_CONNECT_TIMEOUT_SECS",
            "AURA_SESSION_STORE_TASK_TTL_SECS",
            "AURA_SESSION_STORE_SKILLS_TTL_SECS",
        ] {
            unsafe { std::env::remove_var(var) };
        }
    }

    fn expect_file(config: SessionStoreConfig) -> FileSessionStoreConfig {
        match config {
            SessionStoreConfig::File(file) => file,
            other => panic!("expected the file backend, got {other:?}"),
        }
    }

    fn expect_redis(config: SessionStoreConfig) -> RedisSessionStoreConfig {
        match config {
            SessionStoreConfig::Redis(redis) => redis,
            other => panic!("expected the redis backend, got {other:?}"),
        }
    }

    #[test]
    fn defaults_to_memory() {
        let _guard = test_env_lock::lock();
        clear_env();
        let config = SessionStoreConfig::from_env().unwrap();
        assert_eq!(config, SessionStoreConfig::Memory);
        assert_eq!(config.backend(), SessionStoreBackend::Memory);
    }

    #[test]
    fn reads_all_env_vars() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe {
            std::env::set_var("AURA_SESSION_STORE", "redis");
            std::env::set_var("AURA_SESSION_STORE_URL", "redis://envhost:6379");
            std::env::set_var("AURA_SESSION_STORE_PREFIX", "aura:env");
            std::env::set_var("AURA_SESSION_STORE_CONNECT_TIMEOUT_SECS", "2");
            std::env::set_var("AURA_SESSION_STORE_TASK_TTL_SECS", "3600");
            std::env::set_var("AURA_SESSION_STORE_SKILLS_TTL_SECS", "7200");
        }
        let config = SessionStoreConfig::from_env();
        clear_env();
        let redis = expect_redis(config.unwrap());
        assert_eq!(redis.url, "redis://envhost:6379");
        assert_eq!(redis.key_prefix, "aura:env");
        assert_eq!(redis.connect_timeout, Duration::from_secs(2));
        assert_eq!(redis.task_ttl_secs, NonZeroU64::new(3600));
        assert_eq!(redis.skills_ttl_secs, NonZeroU64::new(7200));
    }

    #[test]
    fn redis_fills_defaults_for_unset_vars() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe {
            std::env::set_var("AURA_SESSION_STORE", "redis");
            std::env::set_var("AURA_SESSION_STORE_URL", "redis://envhost:6379");
        }
        let config = SessionStoreConfig::from_env();
        clear_env();
        let redis = expect_redis(config.unwrap());
        assert_eq!(redis.key_prefix, "aura");
        assert_eq!(redis.connect_timeout, Duration::from_secs(5));
        assert_eq!(redis.task_ttl_secs, NonZeroU64::new(86_400));
        assert_eq!(redis.skills_ttl_secs, NonZeroU64::new(86_400));
    }

    #[test]
    fn valkey_is_an_alias_for_redis() {
        assert_eq!(
            "valkey".parse::<SessionStoreBackend>().unwrap(),
            SessionStoreBackend::Redis
        );
    }

    #[test]
    fn file_backend_reads_path() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe {
            std::env::set_var("AURA_SESSION_STORE", "file");
            std::env::set_var("AURA_SESSION_STORE_PATH", "/var/lib/aura/approvals");
            std::env::set_var("AURA_SESSION_STORE_SKILLS_TTL_SECS", "7200");
        }
        let config = SessionStoreConfig::from_env();
        clear_env();
        let file = expect_file(config.unwrap());
        assert_eq!(file.path, "/var/lib/aura/approvals");
        assert_eq!(file.skills_ttl_secs, NonZeroU64::new(7200));
    }

    #[test]
    fn file_backend_defaults_skills_ttl_and_zero_disables_it() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe {
            std::env::set_var("AURA_SESSION_STORE", "file");
            std::env::set_var("AURA_SESSION_STORE_PATH", "/var/lib/aura/approvals");
        }
        let defaulted = SessionStoreConfig::from_env();
        unsafe { std::env::set_var("AURA_SESSION_STORE_SKILLS_TTL_SECS", "0") };
        let disabled = SessionStoreConfig::from_env();
        clear_env();
        assert_eq!(
            expect_file(defaulted.unwrap()).skills_ttl_secs,
            NonZeroU64::new(86_400)
        );
        assert_eq!(expect_file(disabled.unwrap()).skills_ttl_secs, None);
    }

    #[test]
    fn file_requires_path() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe { std::env::set_var("AURA_SESSION_STORE", "file") };
        let err = SessionStoreConfig::from_env().unwrap_err();
        clear_env();
        assert!(err.to_string().contains("AURA_SESSION_STORE_PATH"));
    }

    #[test]
    fn empty_path_is_treated_as_missing() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe {
            std::env::set_var("AURA_SESSION_STORE", "file");
            std::env::set_var("AURA_SESSION_STORE_PATH", "  ");
        }
        let err = SessionStoreConfig::from_env().unwrap_err();
        clear_env();
        assert!(err.to_string().contains("AURA_SESSION_STORE_PATH"));
    }

    #[test]
    fn redis_requires_url() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe { std::env::set_var("AURA_SESSION_STORE", "redis") };
        let err = SessionStoreConfig::from_env().unwrap_err();
        clear_env();
        assert!(err.to_string().contains("AURA_SESSION_STORE_URL"));
    }

    #[test]
    fn unknown_backend_rejected() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe { std::env::set_var("AURA_SESSION_STORE", "postgres") };
        let err = SessionStoreConfig::from_env().unwrap_err();
        clear_env();
        assert!(err.to_string().contains("unknown session store backend"));
    }

    #[test]
    fn non_numeric_ttl_rejected() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe {
            std::env::set_var("AURA_SESSION_STORE", "redis");
            std::env::set_var("AURA_SESSION_STORE_URL", "redis://envhost:6379");
            std::env::set_var("AURA_SESSION_STORE_TASK_TTL_SECS", "soon");
        }
        let err = SessionStoreConfig::from_env().unwrap_err();
        clear_env();
        assert!(
            err.to_string()
                .contains("AURA_SESSION_STORE_TASK_TTL_SECS must be a non-negative integer")
        );
    }

    #[test]
    fn zero_ttl_disables_expiry() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe {
            std::env::set_var("AURA_SESSION_STORE", "redis");
            std::env::set_var("AURA_SESSION_STORE_URL", "redis://envhost:6379");
            std::env::set_var("AURA_SESSION_STORE_TASK_TTL_SECS", "0");
            std::env::set_var("AURA_SESSION_STORE_SKILLS_TTL_SECS", "0");
        }
        let config = SessionStoreConfig::from_env();
        clear_env();
        let redis = expect_redis(config.unwrap());
        assert_eq!(redis.task_ttl_secs, None);
        assert_eq!(redis.skills_ttl_secs, None);
    }

    #[test]
    fn redis_vars_are_ignored_for_memory_backend() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe { std::env::set_var("AURA_SESSION_STORE_TASK_TTL_SECS", "soon") };
        let config = SessionStoreConfig::from_env();
        clear_env();
        assert_eq!(config.unwrap(), SessionStoreConfig::Memory);
    }

    #[test]
    fn empty_env_vars_are_ignored() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe {
            std::env::set_var("AURA_SESSION_STORE", "");
            std::env::set_var("AURA_SESSION_STORE_PREFIX", "  ");
        }
        let config = SessionStoreConfig::from_env();
        clear_env();
        assert_eq!(config.unwrap(), SessionStoreConfig::Memory);
    }

    #[test]
    fn sqlite_backend_parses() {
        let parsed: SessionStoreBackend = "sqlite".parse().unwrap();
        assert_eq!(parsed, SessionStoreBackend::Sqlite);
    }

    #[test]
    fn sqlite_backend_displays() {
        assert_eq!(SessionStoreBackend::Sqlite.to_string(), "sqlite");
    }

    #[test]
    fn sqlite_backend_reads_path_from_env() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe {
            std::env::set_var("AURA_SESSION_STORE", "sqlite");
            std::env::set_var("AURA_SESSION_STORE_SQLITE_PATH", "/var/lib/aura/journal.db");
        }
        let config = SessionStoreConfig::from_env();
        clear_env();
        assert_eq!(
            config.unwrap(),
            SessionStoreConfig::Sqlite(SqliteSessionStoreConfig {
                path: "/var/lib/aura/journal.db".into(),
            })
        );
    }

    #[test]
    fn sqlite_requires_path() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe { std::env::set_var("AURA_SESSION_STORE", "sqlite") };
        let err = SessionStoreConfig::from_env().unwrap_err();
        clear_env();
        assert!(err.to_string().contains("AURA_SESSION_STORE_SQLITE_PATH"));
    }

    #[test]
    fn sqlite_empty_path_is_treated_as_missing() {
        let _guard = test_env_lock::lock();
        clear_env();
        unsafe {
            std::env::set_var("AURA_SESSION_STORE", "sqlite");
            std::env::set_var("AURA_SESSION_STORE_SQLITE_PATH", "  ");
        }
        let err = SessionStoreConfig::from_env().unwrap_err();
        clear_env();
        assert!(err.to_string().contains("AURA_SESSION_STORE_SQLITE_PATH"));
    }
}
