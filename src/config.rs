use crate::models::{Effort, Mode, QqGroupSessionMode};
use anyhow::{Context, Result};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

const WORKSPACE_CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_WORKSPACE_CACHE_ENTRIES: usize = 64;

static VALIDATED_WORKSPACES: OnceLock<RwLock<FxHashMap<String, (Instant, String)>>> =
    OnceLock::new();

/// Execution backend driving `agy` turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecutorBackend {
    /// Persistent warm `agy --input-format stream-json --output-format stream-json` worker pool.
    #[default]
    Persistent,
    /// Legacy one-shot `agy -p --output-format stream-json` per turn.
    Print,
    /// Experimental `agy acp --stdio` JSON-RPC backend.
    Acp,
}

impl ExecutorBackend {
    #[inline]
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Persistent => "persistent",
            Self::Print => "print",
            Self::Acp => "acp",
        }
    }
}

impl fmt::Display for ExecutorBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

const KNOWN_CONFIG_KEYS: &[&str] = &[
    "bot_token",
    "allowed_user_ids",
    "allow_all_users",
    "default_workspace",
    "default_model",
    "default_effort",
    "default_mode",
    "proxy_url",
    "max_concurrent_agy",
    "executor_backend",
    "persistent_idle_timeout_secs",
    "acp_idle_timeout_secs",
    "auto_compact_threshold_tokens",
    "auto_compact_idle_secs",
    "auto_compact_idle_decay_secs",
    "auto_compact_idle_threshold_tokens",
    "image_max_edge",
    "draft_update_interval_ms",
    "interrupt_on_new_message",
    "idle_timeout_secs",
    "max_execution_secs",
    "fish_api_key",
    "fish_reference_id",
    "api_id",
    "api_hash",
    "webhook_url",
    "webhook_port",
    "webhook_secret",
    "qq_app_id",
    "qq_app_secret",
    "qq_allowed_openids",
    "qq_admin_openids",
    "qq_allowed_groups",
    "qq_allow_all_groups",
    "qq_group_session_mode",
    "qq_default_model",
    "qq_default_effort",
    "qq_group_memory_file",
    "qq_markdown_enabled",
    "qq_defang_urls",
    "auto_cleanup_conversations",
];

const DEPRECATED_CONFIG_KEYS: &[&str] = &["ack_reactions", "executor_timeout_secs"];

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub allowed_user_ids: Vec<u64>,
    /// Serving everyone is opt-in: an empty `allowed_user_ids` denies every request unless this
    /// is explicitly set. This daemon runs `agy` with --dangerously-skip-permissions, so the
    /// historical "empty list means allow all" default was remote code execution for anyone who
    /// found the bot.
    #[serde(default)]
    pub allow_all_users: bool,
    #[serde(default = "default_workspace")]
    pub default_workspace: String,
    #[serde(default)]
    pub default_model: String,
    #[serde(default = "default_effort")]
    pub default_effort: String,
    #[serde(default = "default_mode")]
    pub default_mode: String,
    #[serde(default)]
    pub proxy_url: Option<String>,
    /// Global concurrency cap for `agy` subprocesses across Telegram + QQ (`0` = unlimited).
    #[serde(default = "default_max_concurrent_agy")]
    pub max_concurrent_agy: usize,
    /// Execution backend: `"persistent"` (default, alias `"stream-json"`), `"print"`, or `"acp"`.
    #[serde(default = "default_executor_backend")]
    pub executor_backend: String,
    /// Idle reclamation timeout (seconds) for persistent `stream-json` worker processes (`0` = close immediately after turn).
    #[serde(default = "default_persistent_idle_timeout_secs")]
    pub persistent_idle_timeout_secs: u64,
    /// Idle reclamation timeout (seconds) for persistent ACP worker processes.
    #[serde(default = "default_acp_idle_timeout_secs")]
    pub acp_idle_timeout_secs: u64,
    /// Real single-step context watermark (tokens) that schedules silent background `/compact`
    /// once the chat becomes idle. Set to `0` to disable background auto-compaction and fall back
    /// to cooled-down manual hints.
    #[serde(default = "default_auto_compact_threshold_tokens")]
    pub auto_compact_threshold_tokens: u64,
    /// Seconds of chat silence after delivering a reply before background `/compact` runs.
    #[serde(default = "default_auto_compact_idle_secs")]
    pub auto_compact_idle_secs: u64,
    /// Tier-2 idle-decay delay (seconds) before proactively compacting a long-idle session (`0` disables).
    #[serde(default = "default_auto_compact_idle_decay_secs")]
    pub auto_compact_idle_decay_secs: u64,
    /// Tier-2 idle-decay context threshold (tokens) paired with `auto_compact_idle_decay_secs` (`0` disables).
    #[serde(default = "default_auto_compact_idle_threshold_tokens")]
    pub auto_compact_idle_threshold_tokens: u64,
    /// Maximum longest-edge pixel dimension for inbound chat images before downscaling via
    /// `ffmpeg` when available (`0` disables automatic downscaling).
    #[serde(default = "default_image_max_edge")]
    pub image_max_edge: u32,
    #[serde(default = "default_draft_update_interval_ms")]
    pub draft_update_interval_ms: u64,
    #[serde(default = "default_true")]
    pub interrupt_on_new_message: bool,
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    #[serde(default = "default_max_execution_secs")]
    pub max_execution_secs: u64,
    #[serde(default)]
    pub fish_api_key: Option<String>,
    #[serde(default)]
    pub fish_reference_id: Option<String>,
    #[serde(default)]
    pub api_id: Option<i64>,
    #[serde(default)]
    pub api_hash: Option<String>,
    #[serde(default)]
    pub webhook_url: Option<String>,
    #[serde(default = "default_webhook_port")]
    pub webhook_port: u16,
    #[serde(default)]
    pub webhook_secret: Option<String>,

    // QQ Bot configuration (Open Platform)
    #[serde(default)]
    pub qq_app_id: Option<String>,
    #[serde(default)]
    pub qq_app_secret: Option<String>,
    #[serde(default)]
    pub qq_allowed_openids: Vec<String>,
    /// Privileged QQ Admin OpenIDs permitted to run sensitive commands in shared groups.
    #[serde(default)]
    pub qq_admin_openids: Vec<String>,
    /// Group OpenIDs allowed to talk to the bot. A sender whitelist entry does not grant access
    /// to an unlisted group.
    #[serde(default)]
    pub qq_allowed_groups: Vec<String>,
    #[serde(default)]
    pub qq_allow_all_groups: bool,
    #[serde(default = "default_qq_group_session_mode")]
    pub qq_group_session_mode: String,
    /// Optional default model override for newly created QQ sessions (`None` falls back to `default_model`).
    #[serde(default)]
    pub qq_default_model: Option<String>,
    /// Optional default effort override for newly created QQ sessions (default `Some("medium")`; empty string clears to `None` -> `default_effort`).
    #[serde(default = "default_qq_default_effort")]
    pub qq_default_effort: Option<String>,
    /// Optional workspace-relative or absolute path to a persistent group memory file
    /// (e.g. `"qq-group-memory.md"`) automatically injected on fresh QQ group sessions (`first_turn`).
    #[serde(default)]
    pub qq_group_memory_file: Option<String>,
    /// Optional override for QQ `msg_type=2` Markdown replies: `None` = auto-probe (default),
    /// `Some(false)` = skip probe and send plain text directly, `Some(true)` = prefer Markdown.
    #[serde(default)]
    pub qq_markdown_enabled: Option<bool>,
    /// When true (default), auto-defang raw URLs and retry once if QQ `msg_type=0` rejects a reply
    /// due to unwhitelisted domains, preventing silent reply drops.
    #[serde(default = "default_true")]
    pub qq_defang_urls: bool,
    /// When true (default), periodically runs idle `agy conversations compact --yes --delete-backups`
    /// maintenance to keep local conversation storage bounded after `agy 1.5.15+`.
    #[serde(default = "default_true")]
    pub auto_cleanup_conversations: bool,
}

fn redacted_str(secret: &str) -> &'static str {
    if secret.trim().is_empty() {
        ""
    } else {
        "[REDACTED]"
    }
}

fn redacted_opt(secret: &Option<String>) -> Option<&'static str> {
    secret.as_deref().map(redacted_str)
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("bot_token", &redacted_str(&self.bot_token))
            .field("allowed_user_ids", &self.allowed_user_ids)
            .field("allow_all_users", &self.allow_all_users)
            .field("default_workspace", &self.default_workspace)
            .field("default_model", &self.default_model)
            .field("default_effort", &self.default_effort)
            .field("default_mode", &self.default_mode)
            .field("proxy_url", &self.proxy_url)
            .field("max_concurrent_agy", &self.max_concurrent_agy)
            .field("executor_backend", &self.executor_backend)
            .field(
                "persistent_idle_timeout_secs",
                &self.persistent_idle_timeout_secs,
            )
            .field("acp_idle_timeout_secs", &self.acp_idle_timeout_secs)
            .field(
                "auto_compact_threshold_tokens",
                &self.auto_compact_threshold_tokens,
            )
            .field("auto_compact_idle_secs", &self.auto_compact_idle_secs)
            .field(
                "auto_compact_idle_decay_secs",
                &self.auto_compact_idle_decay_secs,
            )
            .field(
                "auto_compact_idle_threshold_tokens",
                &self.auto_compact_idle_threshold_tokens,
            )
            .field("image_max_edge", &self.image_max_edge)
            .field("draft_update_interval_ms", &self.draft_update_interval_ms)
            .field("interrupt_on_new_message", &self.interrupt_on_new_message)
            .field("idle_timeout_secs", &self.idle_timeout_secs)
            .field("max_execution_secs", &self.max_execution_secs)
            .field("fish_api_key", &redacted_opt(&self.fish_api_key))
            .field("fish_reference_id", &self.fish_reference_id)
            .field("api_id", &self.api_id)
            .field("api_hash", &redacted_opt(&self.api_hash))
            .field("webhook_url", &self.webhook_url)
            .field("webhook_port", &self.webhook_port)
            .field("webhook_secret", &redacted_opt(&self.webhook_secret))
            .field("qq_app_id", &self.qq_app_id)
            .field("qq_app_secret", &redacted_opt(&self.qq_app_secret))
            .field("qq_allowed_openids", &self.qq_allowed_openids)
            .field("qq_admin_openids", &self.qq_admin_openids)
            .field("qq_allowed_groups", &self.qq_allowed_groups)
            .field("qq_allow_all_groups", &self.qq_allow_all_groups)
            .field("qq_group_session_mode", &self.qq_group_session_mode)
            .field("qq_default_model", &self.qq_default_model)
            .field("qq_default_effort", &self.qq_default_effort)
            .field("qq_group_memory_file", &self.qq_group_memory_file)
            .field("qq_markdown_enabled", &self.qq_markdown_enabled)
            .field("qq_defang_urls", &self.qq_defang_urls)
            .field(
                "auto_cleanup_conversations",
                &self.auto_cleanup_conversations,
            )
            .finish()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bot_token: String::new(),
            allowed_user_ids: Vec::new(),
            allow_all_users: false,
            default_workspace: default_workspace(),
            default_model: String::new(),
            default_effort: default_effort(),
            default_mode: default_mode(),
            proxy_url: None,
            max_concurrent_agy: default_max_concurrent_agy(),
            executor_backend: default_executor_backend(),
            persistent_idle_timeout_secs: default_persistent_idle_timeout_secs(),
            acp_idle_timeout_secs: default_acp_idle_timeout_secs(),
            auto_compact_threshold_tokens: default_auto_compact_threshold_tokens(),
            auto_compact_idle_secs: default_auto_compact_idle_secs(),
            auto_compact_idle_decay_secs: default_auto_compact_idle_decay_secs(),
            auto_compact_idle_threshold_tokens: default_auto_compact_idle_threshold_tokens(),
            image_max_edge: default_image_max_edge(),
            draft_update_interval_ms: default_draft_update_interval_ms(),
            interrupt_on_new_message: true,
            idle_timeout_secs: default_idle_timeout_secs(),
            max_execution_secs: default_max_execution_secs(),
            fish_api_key: None,
            fish_reference_id: None,
            api_id: None,
            api_hash: None,
            webhook_url: None,
            webhook_port: default_webhook_port(),
            webhook_secret: None,
            qq_app_id: None,
            qq_app_secret: None,
            qq_allowed_openids: Vec::new(),
            qq_admin_openids: Vec::new(),
            qq_allowed_groups: Vec::new(),
            qq_allow_all_groups: false,
            qq_group_session_mode: default_qq_group_session_mode(),
            qq_default_model: None,
            qq_default_effort: default_qq_default_effort(),
            qq_group_memory_file: None,
            qq_markdown_enabled: None,
            qq_defang_urls: true,
            auto_cleanup_conversations: true,
        }
    }
}

fn default_max_concurrent_agy() -> usize {
    2
}

fn default_executor_backend() -> String {
    ExecutorBackend::Persistent.as_str().to_string()
}

fn default_persistent_idle_timeout_secs() -> u64 {
    360
}

fn default_acp_idle_timeout_secs() -> u64 {
    300
}

fn default_auto_compact_threshold_tokens() -> u64 {
    160_000
}

fn default_auto_compact_idle_secs() -> u64 {
    30
}

fn default_auto_compact_idle_decay_secs() -> u64 {
    1800
}

fn default_auto_compact_idle_threshold_tokens() -> u64 {
    95_000
}

fn default_qq_default_effort() -> Option<String> {
    Some(Effort::Medium.as_str().to_string())
}

fn default_image_max_edge() -> u32 {
    1280
}

fn default_webhook_port() -> u16 {
    8443
}

fn default_qq_group_session_mode() -> String {
    QqGroupSessionMode::Group.as_str().to_string()
}

fn default_workspace() -> String {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .to_string_lossy()
        .into_owned()
}

fn default_effort() -> String {
    Effort::High.as_str().to_string()
}

fn default_mode() -> String {
    Mode::AcceptEdits.as_str().to_string()
}

fn default_draft_update_interval_ms() -> u64 {
    1000
}

fn default_true() -> bool {
    true
}

fn default_idle_timeout_secs() -> u64 {
    420
}

fn default_max_execution_secs() -> u64 {
    3600
}

/// Expands leading `~` or `~/` against `dirs::home_dir()`.
#[must_use]
pub fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(stripped) = trimmed.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(stripped);
        }
    } else if trimmed == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    }
    PathBuf::from(trimmed)
}

/// Resolves and ensures a workspace directory exists, falling back to `$HOME` or `/tmp`.
/// Validated paths are cached briefly to avoid repeated blocking `stat()` syscalls on hot turns.
#[must_use]
pub fn ensure_valid_workspace(raw_workspace: &str) -> String {
    let expanded = expand_tilde(raw_workspace);
    let expanded_str = expanded.to_string_lossy().into_owned();
    let cache = VALIDATED_WORKSPACES.get_or_init(|| RwLock::new(FxHashMap::default()));
    if let Ok(guard) = cache.read()
        && let Some((verified_at, cached_path)) = guard.get(&expanded_str)
        && verified_at.elapsed() < WORKSPACE_CACHE_TTL
    {
        return cached_path.clone();
    }

    let resolved = if expanded.is_dir() || std::fs::create_dir_all(&expanded).is_ok() {
        expanded_str.clone()
    } else {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .to_string_lossy()
            .into_owned()
    };

    if let Ok(mut guard) = cache.write() {
        if guard.len() >= MAX_WORKSPACE_CACHE_ENTRIES {
            guard.retain(|_, (ts, _)| ts.elapsed() < WORKSPACE_CACHE_TTL);
            if guard.len() >= MAX_WORKSPACE_CACHE_ENTRIES {
                guard.clear();
            }
        }
        guard.insert(expanded_str, (Instant::now(), resolved.clone()));
    }
    resolved
}

fn env_non_empty(
    env_get: &impl Fn(&str) -> Option<String>,
    primary: &str,
    fallback: Option<&str>,
) -> Option<String> {
    env_get(primary)
        .or_else(|| fallback.and_then(env_get))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn env_csv_with(
    env_get: &impl Fn(&str) -> Option<String>,
    primary: &str,
    fallback: &str,
) -> Vec<String> {
    env_get(primary)
        .or_else(|| env_get(fallback))
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn env_user_ids_with(env_get: &impl Fn(&str) -> Option<String>) -> Vec<u64> {
    env_get("AGYGRAM_ALLOWED_USER_IDS")
        .or_else(|| env_get("ALLOWED_USER_IDS"))
        .unwrap_or_default()
        .split(',')
        .filter_map(|part| part.trim().parse::<u64>().ok())
        .collect()
}

fn env_flag_set_with(env_get: &impl Fn(&str) -> Option<String>, key: &str) -> bool {
    env_get(key).is_some_and(|value| {
        let v = value.trim();
        v == "1"
            || v.eq_ignore_ascii_case("true")
            || v.eq_ignore_ascii_case("yes")
            || v.eq_ignore_ascii_case("on")
    })
}

fn trim_opt(opt: &mut Option<String>) {
    if let Some(val) = opt {
        let trimmed = val.trim();
        if trimmed.is_empty() {
            *opt = None;
        } else if trimmed.len() != val.len() {
            *val = trimmed.to_string();
        }
    }
}

fn trim_vec(items: &mut Vec<String>) {
    items.retain_mut(|item| {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            false
        } else {
            if trimmed.len() != item.len() {
                *item = trimmed.to_string();
            }
            true
        }
    });
}

impl Config {
    /// Loads configuration from [`Config::get_config_path`] and environment overrides.
    ///
    /// # Errors
    /// Returns an error if the config file is unreadable/invalid TOML, or if neither a config file
    /// nor bot credentials in environment variables are present.
    pub fn load() -> Result<Self> {
        let (cfg, _) = Self::load_with_path()?;
        Ok(cfg)
    }

    /// Loads configuration together with the resolved config file path (without creating directories).
    ///
    /// # Errors
    /// Returns an error under the same conditions as [`Config::load`].
    pub fn load_with_path() -> Result<(Self, PathBuf)> {
        let config_path = Self::get_config_path()?;
        let cfg = Self::load_from_path_with_env(&config_path, |key| std::env::var(key).ok())?;
        Ok((cfg, config_path))
    }

    fn load_from_path_with_env(
        config_path: &Path,
        env_get: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let (mut config, file_existed, explicit_webhook_port) = if config_path.exists() {
            let content = std::fs::read_to_string(config_path)
                .with_context(|| format!("Failed to read config from {}", config_path.display()))?;
            if let Ok(table) = toml::from_str::<toml::Table>(&content) {
                for key in table.keys() {
                    let key_str = key.as_str();
                    if DEPRECATED_CONFIG_KEYS.contains(&key_str) {
                        tracing::debug!(
                            "Deprecated configuration key `{}` in {}; ignoring",
                            key,
                            config_path.display()
                        );
                    } else if !KNOWN_CONFIG_KEYS.contains(&key_str) {
                        tracing::warn!(
                            "Unknown configuration key `{}` in {}; ignoring",
                            key,
                            config_path.display()
                        );
                    }
                }
                let has_webhook_port = table.contains_key("webhook_port");
                let cfg: Config = toml::from_str(&content).with_context(|| {
                    format!("Failed to parse TOML from {}", config_path.display())
                })?;
                (cfg, true, has_webhook_port)
            } else {
                let cfg: Config = toml::from_str(&content).with_context(|| {
                    format!("Failed to parse TOML from {}", config_path.display())
                })?;
                (cfg, true, false)
            }
        } else {
            (Config::default(), false, false)
        };

        config.normalize();
        config.apply_env_overrides(&env_get, explicit_webhook_port);
        config.normalize();

        if !config.has_telegram() && !config.has_qq() {
            if file_existed {
                anyhow::bail!(
                    "Neither Telegram bot_token nor QQ qq_app_id/qq_app_secret is configured in {}. Please configure at least one bot service.",
                    config_path.display()
                );
            }
            anyhow::bail!(
                "Config file not found at {}. Please copy config.example.toml to {} and configure your bot_token or QQ app credentials.",
                config_path.display(),
                config_path.display()
            );
        }

        Ok(config)
    }

    fn apply_env_overrides(
        &mut self,
        env_get: &impl Fn(&str) -> Option<String>,
        explicit_webhook_port: bool,
    ) {
        if (self.bot_token == "YOUR_TELEGRAM_BOT_TOKEN" || self.bot_token.trim().is_empty())
            && let Some(env_token) =
                env_non_empty(env_get, "AGYGRAM_BOT_TOKEN", Some("TELEGRAM_BOT_TOKEN"))
        {
            self.bot_token = env_token;
        }

        if self.allowed_user_ids.is_empty() {
            let from_env = env_user_ids_with(env_get);
            if !from_env.is_empty() {
                self.allowed_user_ids = from_env;
            }
        }

        if !self.allow_all_users && env_flag_set_with(env_get, "AGYGRAM_ALLOW_ALL_USERS") {
            self.allow_all_users = true;
        }

        if self.proxy_url.is_none() {
            self.proxy_url = env_non_empty(env_get, "HTTPS_PROXY", Some("HTTP_PROXY"));
        }
        if let Some(max_c) = env_non_empty(env_get, "AGYGRAM_MAX_CONCURRENT_AGY", None)
            .and_then(|s| s.parse::<usize>().ok())
        {
            self.max_concurrent_agy = max_c;
        }
        if let Some(backend) = env_non_empty(env_get, "AGYGRAM_EXECUTOR_BACKEND", None) {
            self.executor_backend = backend;
        }
        if let Some(timeout) = env_non_empty(env_get, "AGYGRAM_PERSISTENT_IDLE_TIMEOUT_SECS", None)
            .and_then(|s| s.parse::<u64>().ok())
        {
            self.persistent_idle_timeout_secs = timeout;
        }
        if let Some(timeout) = env_non_empty(env_get, "AGYGRAM_ACP_IDLE_TIMEOUT_SECS", None)
            .and_then(|s| s.parse::<u64>().ok())
        {
            self.acp_idle_timeout_secs = timeout;
        }
        if let Some(threshold) =
            env_non_empty(env_get, "AGYGRAM_AUTO_COMPACT_THRESHOLD_TOKENS", None)
                .and_then(|s| s.parse::<u64>().ok())
        {
            self.auto_compact_threshold_tokens = threshold;
        }
        if let Some(idle_secs) = env_non_empty(env_get, "AGYGRAM_AUTO_COMPACT_IDLE_SECS", None)
            .and_then(|s| s.parse::<u64>().ok())
        {
            self.auto_compact_idle_secs = idle_secs;
        }
        if let Some(decay_secs) =
            env_non_empty(env_get, "AGYGRAM_AUTO_COMPACT_IDLE_DECAY_SECS", None)
                .and_then(|s| s.parse::<u64>().ok())
        {
            self.auto_compact_idle_decay_secs = decay_secs;
        }
        if let Some(idle_thresh) =
            env_non_empty(env_get, "AGYGRAM_AUTO_COMPACT_IDLE_THRESHOLD_TOKENS", None)
                .and_then(|s| s.parse::<u64>().ok())
        {
            self.auto_compact_idle_threshold_tokens = idle_thresh;
        }
        if let Some(max_edge) = env_non_empty(env_get, "AGYGRAM_IMAGE_MAX_EDGE", None)
            .and_then(|s| s.parse::<u32>().ok())
        {
            self.image_max_edge = max_edge;
        }
        if self.fish_api_key.is_none() {
            self.fish_api_key = env_non_empty(env_get, "FISH_API_KEY", None);
        }
        if self.fish_reference_id.is_none() {
            self.fish_reference_id = env_non_empty(env_get, "FISH_REFERENCE_ID", None);
        }
        if self.api_id.is_none() {
            self.api_id = env_non_empty(env_get, "TG_API_ID", None).and_then(|s| s.parse().ok());
        }
        if self.api_hash.is_none() {
            self.api_hash = env_non_empty(env_get, "TG_API_HASH", None);
        }
        if self.webhook_url.is_none() {
            self.webhook_url = env_non_empty(env_get, "AGYGRAM_WEBHOOK_URL", None);
        }
        if !explicit_webhook_port
            && let Some(port) = env_non_empty(env_get, "AGYGRAM_WEBHOOK_PORT", None)
                .and_then(|s| s.parse::<u16>().ok())
        {
            self.webhook_port = port;
        }
        if self.webhook_secret.is_none() {
            self.webhook_secret = env_non_empty(env_get, "AGYGRAM_WEBHOOK_SECRET", None);
        }

        if self.qq_app_id.is_none() {
            self.qq_app_id = env_non_empty(env_get, "AGYGRAM_QQ_APP_ID", Some("QQ_APP_ID"));
        }
        if self.qq_app_secret.is_none() {
            self.qq_app_secret =
                env_non_empty(env_get, "AGYGRAM_QQ_APP_SECRET", Some("QQ_APP_SECRET"));
        }
        if self.qq_allowed_openids.is_empty() {
            let env_openids =
                env_csv_with(env_get, "AGYGRAM_QQ_ALLOWED_OPENIDS", "QQ_ALLOWED_OPENIDS");
            if !env_openids.is_empty() {
                self.qq_allowed_openids = env_openids;
            }
        }
        if self.qq_admin_openids.is_empty() {
            let env_admins = env_csv_with(env_get, "AGYGRAM_QQ_ADMIN_OPENIDS", "QQ_ADMIN_OPENIDS");
            if !env_admins.is_empty() {
                self.qq_admin_openids = env_admins;
            }
        }
        if self.qq_allowed_groups.is_empty() {
            let env_groups =
                env_csv_with(env_get, "AGYGRAM_QQ_ALLOWED_GROUPS", "QQ_ALLOWED_GROUPS");
            if !env_groups.is_empty() {
                self.qq_allowed_groups = env_groups;
            }
        }
        if !self.qq_allow_all_groups && env_flag_set_with(env_get, "AGYGRAM_QQ_ALLOW_ALL_GROUPS") {
            self.qq_allow_all_groups = true;
        }
        if let Some(mode) = env_non_empty(env_get, "AGYGRAM_QQ_GROUP_SESSION_MODE", None) {
            self.qq_group_session_mode = mode;
        }
        if let Some(raw_qq_model) = env_get("AGYGRAM_QQ_DEFAULT_MODEL") {
            let trimmed = raw_qq_model.trim();
            self.qq_default_model = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if let Some(raw_qq_effort) = env_get("AGYGRAM_QQ_DEFAULT_EFFORT") {
            let trimmed = raw_qq_effort.trim();
            self.qq_default_effort = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if self.qq_group_memory_file.is_none() {
            self.qq_group_memory_file =
                env_non_empty(env_get, "AGYGRAM_QQ_GROUP_MEMORY_FILE", None);
        }
        if self.qq_markdown_enabled.is_none()
            && let Some(raw_md) = env_non_empty(env_get, "AGYGRAM_QQ_MARKDOWN_ENABLED", None)
        {
            if raw_md.eq_ignore_ascii_case("true")
                || raw_md == "1"
                || raw_md.eq_ignore_ascii_case("yes")
                || raw_md.eq_ignore_ascii_case("on")
            {
                self.qq_markdown_enabled = Some(true);
            } else if raw_md.eq_ignore_ascii_case("false")
                || raw_md == "0"
                || raw_md.eq_ignore_ascii_case("no")
                || raw_md.eq_ignore_ascii_case("off")
            {
                self.qq_markdown_enabled = Some(false);
            }
        }
        if let Some(raw_defang) = env_non_empty(env_get, "AGYGRAM_QQ_DEFANG_URLS", None) {
            self.qq_defang_urls = !(raw_defang.eq_ignore_ascii_case("false")
                || raw_defang == "0"
                || raw_defang.eq_ignore_ascii_case("no")
                || raw_defang.eq_ignore_ascii_case("off"));
        }
        if let Some(raw_cleanup) =
            env_non_empty(env_get, "AGYGRAM_AUTO_CLEANUP_CONVERSATIONS", None)
        {
            self.auto_cleanup_conversations = !(raw_cleanup.eq_ignore_ascii_case("false")
                || raw_cleanup == "0"
                || raw_cleanup.eq_ignore_ascii_case("no")
                || raw_cleanup.eq_ignore_ascii_case("off"));
        }
    }

    fn normalize(&mut self) {
        let trimmed_tok = self.bot_token.trim();
        if trimmed_tok.len() != self.bot_token.len() {
            self.bot_token = trimmed_tok.to_string();
        }
        trim_opt(&mut self.proxy_url);
        trim_opt(&mut self.fish_api_key);
        trim_opt(&mut self.fish_reference_id);
        trim_opt(&mut self.api_hash);
        trim_opt(&mut self.webhook_url);
        trim_opt(&mut self.webhook_secret);
        trim_opt(&mut self.qq_app_id);
        trim_opt(&mut self.qq_app_secret);
        trim_opt(&mut self.qq_default_model);
        trim_opt(&mut self.qq_default_effort);
        trim_opt(&mut self.qq_group_memory_file);
        trim_vec(&mut self.qq_allowed_openids);
        trim_vec(&mut self.qq_admin_openids);
        trim_vec(&mut self.qq_allowed_groups);

        let trimmed_backend = self.executor_backend.trim();
        if trimmed_backend.eq_ignore_ascii_case("acp") {
            if self.executor_backend != "acp" {
                self.executor_backend = "acp".to_string();
            }
        } else if trimmed_backend.eq_ignore_ascii_case("print") {
            if self.executor_backend != "print" {
                self.executor_backend = "print".to_string();
            }
        } else if trimmed_backend.is_empty()
            || trimmed_backend.eq_ignore_ascii_case("persistent")
            || trimmed_backend.eq_ignore_ascii_case("stream-json")
            || trimmed_backend.eq_ignore_ascii_case("stream_json")
        {
            if self.executor_backend != "persistent" {
                self.executor_backend = "persistent".to_string();
            }
        } else {
            tracing::warn!(
                "Invalid executor_backend {:?}; falling back to \"persistent\"",
                self.executor_backend
            );
            self.executor_backend = "persistent".to_string();
        }

        let trimmed_model = self.default_model.trim();
        if trimmed_model.is_empty() {
            if !self.default_model.is_empty() {
                self.default_model.clear();
            }
        } else {
            let norm_model = crate::models::normalize_model_name(trimmed_model);
            if norm_model.as_ref() != self.default_model {
                self.default_model = norm_model.into_owned();
            }
        }

        if let Some(ref qq_model) = self.qq_default_model {
            let norm_model = crate::models::normalize_model_name(qq_model);
            if norm_model.is_empty() {
                self.qq_default_model = None;
            } else if norm_model.as_ref() != qq_model {
                self.qq_default_model = Some(norm_model.into_owned());
            }
        }

        if let Some(ref qq_effort) = self.qq_default_effort {
            if let Ok(parsed) = qq_effort.parse::<Effort>() {
                let canonical = parsed.as_str();
                if qq_effort != canonical {
                    self.qq_default_effort = Some(canonical.to_string());
                }
            } else {
                tracing::warn!(
                    "Invalid qq_default_effort {:?}; clearing override to inherit default_effort",
                    qq_effort
                );
                self.qq_default_effort = None;
            }
        }

        if let Ok(parsed) = self.default_effort.parse::<Effort>() {
            self.default_effort = parsed.as_str().to_string();
        } else if !self.default_effort.trim().is_empty() {
            tracing::warn!(
                "Invalid default_effort {:?}; falling back to {:?}",
                self.default_effort,
                Effort::default().as_str()
            );
            self.default_effort = Effort::default().as_str().to_string();
        } else {
            self.default_effort = Effort::default().as_str().to_string();
        }

        if let Ok(parsed) = self.default_mode.parse::<Mode>() {
            self.default_mode = parsed.as_str().to_string();
        } else if !self.default_mode.trim().is_empty() {
            tracing::warn!(
                "Invalid default_mode {:?}; falling back to {:?}",
                self.default_mode,
                Mode::default().as_str()
            );
            self.default_mode = Mode::default().as_str().to_string();
        } else {
            self.default_mode = Mode::default().as_str().to_string();
        }

        if let Ok(parsed) = self.qq_group_session_mode.parse::<QqGroupSessionMode>() {
            self.qq_group_session_mode = parsed.as_str().to_string();
        } else if !self.qq_group_session_mode.trim().is_empty() {
            tracing::warn!(
                "Invalid qq_group_session_mode {:?}; falling back to {:?}",
                self.qq_group_session_mode,
                QqGroupSessionMode::default().as_str()
            );
            self.qq_group_session_mode = QqGroupSessionMode::default().as_str().to_string();
        } else {
            self.qq_group_session_mode = QqGroupSessionMode::default().as_str().to_string();
        }
    }

    /// Typed execution backend resolved from `executor_backend`.
    #[inline]
    #[must_use]
    pub fn executor_backend_enum(&self) -> ExecutorBackend {
        let trimmed = self.executor_backend.trim();
        if trimmed.eq_ignore_ascii_case("acp") {
            ExecutorBackend::Acp
        } else if trimmed.eq_ignore_ascii_case("print") {
            ExecutorBackend::Print
        } else {
            ExecutorBackend::Persistent
        }
    }

    /// Returns `true` when configured to use the persistent `stream-json` worker pool.
    #[allow(dead_code)]
    #[inline]
    #[must_use]
    pub fn use_persistent_backend(&self) -> bool {
        self.executor_backend_enum() == ExecutorBackend::Persistent
    }

    /// Returns `true` when configured to use the persistent `agy acp --stdio` executor backend.
    #[allow(dead_code)]
    #[inline]
    #[must_use]
    pub fn use_acp_backend(&self) -> bool {
        self.executor_backend_enum() == ExecutorBackend::Acp
    }

    /// Effective default model for newly created QQ sessions (`qq_default_model` or `default_model`).
    #[inline]
    #[must_use]
    pub fn effective_qq_model(&self) -> &str {
        self.qq_default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.default_model.as_str())
    }

    /// Effective default reasoning effort for newly created QQ sessions (`qq_default_effort` or `default_effort`).
    #[inline]
    #[must_use]
    pub fn effective_qq_effort(&self) -> &str {
        self.qq_default_effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.default_effort.as_str())
    }

    /// Typed QQ group session isolation mode parsed from `qq_group_session_mode`.
    #[inline]
    #[must_use]
    pub fn qq_group_session_mode_enum(&self) -> QqGroupSessionMode {
        self.qq_group_session_mode.parse().unwrap_or_default()
    }

    #[inline]
    #[must_use]
    pub fn has_telegram(&self) -> bool {
        !self.bot_token.trim().is_empty() && self.bot_token != "YOUR_TELEGRAM_BOT_TOKEN"
    }

    #[inline]
    #[must_use]
    pub fn has_qq(&self) -> bool {
        let id_ok = self
            .qq_app_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let sec_ok = self
            .qq_app_secret
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        id_ok && sec_ok
    }

    #[must_use]
    pub fn get_valid_workspace(&self) -> String {
        ensure_valid_workspace(&self.default_workspace)
    }

    fn config_dir_from_custom_path(custom_path: Option<&str>) -> PathBuf {
        if let Some(trimmed) = custom_path.map(str::trim).filter(|s| !s.is_empty()) {
            let path = Path::new(trimmed);
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                return parent.to_path_buf();
            }
            return PathBuf::from(".");
        }
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
        home.join(".config").join("agygram")
    }

    /// Resolves the directory containing `config.toml` and `sessions.json`.
    /// When `AGYGRAM_CONFIG_PATH` is set, returns its `parent()` directory;
    /// otherwise returns `~/.config/agygram`.
    #[must_use]
    pub fn get_config_dir() -> PathBuf {
        let custom = std::env::var("AGYGRAM_CONFIG_PATH").ok();
        Self::config_dir_from_custom_path(custom.as_deref())
    }

    /// Resolves the path to `config.toml` without creating parent directories.
    pub fn get_config_path() -> Result<PathBuf> {
        if let Ok(custom_path) = std::env::var("AGYGRAM_CONFIG_PATH") {
            let trimmed = custom_path.trim();
            if !trimmed.is_empty() {
                return Ok(PathBuf::from(trimmed));
            }
        }

        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
        Ok(home.join(".config").join("agygram").join("config.toml"))
    }

    /// An explicit whitelist always wins; with none configured, access is denied unless the
    /// operator opted in to serving everyone.
    #[inline]
    #[must_use]
    pub fn is_user_allowed(&self, user_id: u64) -> bool {
        if self.allowed_user_ids.is_empty() {
            return self.allow_all_users;
        }
        self.allowed_user_ids.contains(&user_id)
    }

    #[inline]
    #[must_use]
    pub fn denies_everyone(&self) -> bool {
        self.allowed_user_ids.is_empty() && !self.allow_all_users
    }

    /// An explicit `qq_allowed_openids` whitelist always wins over `allow_all_users`, matching
    /// Telegram's [`Config::is_user_allowed`] semantics.
    #[inline]
    #[must_use]
    pub fn is_qq_user_allowed(&self, openid: &str) -> bool {
        if self.qq_allowed_openids.is_empty() {
            return self.allow_all_users;
        }
        let target = openid.trim();
        self.qq_allowed_openids
            .iter()
            .any(|allowed| allowed.trim() == target)
    }

    /// Returns `true` when `openid` has privileged QQ admin permissions (e.g. `/file`, `/resume`,
    /// `/cd`, `/workspace`, `/rules`, `/sandbox`, `/remote`).
    ///
    /// When `qq_admin_openids` is non-empty, only listed IDs are admins.
    /// Otherwise falls back for backwards compatibility to entries in `qq_allowed_openids`
    /// that are not listed in `qq_allowed_groups`.
    #[inline]
    #[must_use]
    pub fn is_qq_admin(&self, openid: &str) -> bool {
        let target = openid.trim();
        if target.is_empty() {
            return false;
        }
        if !self.qq_admin_openids.is_empty() {
            return self
                .qq_admin_openids
                .iter()
                .any(|allowed| allowed.trim() == target);
        }
        let in_allowed = self
            .qq_allowed_openids
            .iter()
            .any(|allowed| allowed.trim() == target);
        let in_groups = self
            .qq_allowed_groups
            .iter()
            .any(|group| group.trim() == target);
        in_allowed && !in_groups
    }

    /// Group access is governed by the group whitelist (or the explicit allow-all switch).
    /// A user whitelist entry only grants that user's private chat; it must not open every group
    /// the bot happens to be in.
    #[inline]
    #[must_use]
    pub fn is_qq_group_allowed(&self, group_openid: &str, _sender_openid: &str) -> bool {
        if self.allow_all_users || self.qq_allow_all_groups {
            return true;
        }
        let target = group_openid.trim();
        let listed = |ids: &[String]| ids.iter().any(|id| id.trim() == target);
        // `qq_allowed_openids` historically carried group ids too; keep those configs working.
        listed(&self.qq_allowed_groups) || listed(&self.qq_allowed_openids)
    }

    #[inline]
    #[must_use]
    pub fn denies_qq_everyone(&self) -> bool {
        self.qq_allowed_openids.is_empty()
            && self.qq_allowed_groups.is_empty()
            && !self.allow_all_users
            && !self.qq_allow_all_groups
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn parse(fragment: &str) -> Config {
        toml::from_str(fragment).expect("config fragment should parse")
    }

    #[test]
    fn empty_whitelist_denies_everyone_unless_explicitly_public() {
        let locked = parse("bot_token = \"t\"\n");
        assert!(locked.allowed_user_ids.is_empty());
        assert!(!locked.is_user_allowed(1));
        assert!(!locked.is_user_allowed(0));
        assert!(locked.denies_everyone());

        let public = parse("bot_token = \"t\"\nallow_all_users = true\n");
        assert!(public.is_user_allowed(42));
        assert!(!public.denies_everyone());
    }

    #[test]
    fn explicit_whitelist_wins_over_allow_all() {
        let strict = parse("bot_token = \"t\"\nallowed_user_ids = [7]\nallow_all_users = true\n");
        assert!(strict.is_user_allowed(7));
        assert!(!strict.is_user_allowed(99));
    }

    #[test]
    fn qq_group_access_requires_the_group_to_be_listed() {
        let cfg = parse(
            "bot_token = \"t\"\nqq_allowed_openids = [\"USER\"]\nqq_allowed_groups = [\"GROUP\"]\n",
        );
        assert!(cfg.is_qq_group_allowed("GROUP", "ANYONE"));
        assert!(
            !cfg.is_qq_group_allowed("OTHER", "USER"),
            "a whitelisted sender must not open an unlisted group"
        );
        assert!(!cfg.is_qq_group_allowed("OTHER", "ANYONE"));

        let legacy = parse("bot_token = \"t\"\nqq_allowed_openids = [\"GROUP\"]\n");
        assert!(
            legacy.is_qq_group_allowed("GROUP", "ANYONE"),
            "group ids kept in qq_allowed_openids must stay valid"
        );

        let open = parse("bot_token = \"t\"\nqq_allow_all_groups = true\n");
        assert!(open.is_qq_group_allowed("ANY", "ANYONE"));
    }

    #[test]
    fn legacy_fields_still_deserialize_with_defaults() {
        // An older config.toml written before these keys existed must keep loading.
        let legacy = parse(
            "bot_token = \"t\"\nallowed_user_ids = [123]\ndefault_workspace = \"/tmp\"\ndefault_model = \"\"\ndefault_effort = \"high\"\ndefault_mode = \"accept-edits\"\ndraft_update_interval_ms = 1000\ninterrupt_on_new_message = true\nexecutor_timeout_secs = 300\n",
        );
        assert_eq!(legacy.allowed_user_ids, vec![123]);
        assert!(!legacy.allow_all_users);
    }

    #[test]
    fn debug_formatting_redacts_all_secrets() {
        let cfg = Config {
            bot_token: "123456:SECRET_TG_TOKEN".into(),
            fish_api_key: Some("fish-secret-key".into()),
            api_hash: Some("tg-api-hash-secret".into()),
            webhook_secret: Some("wh-secret".into()),
            qq_app_secret: Some("qq-secret".into()),
            ..Config::default()
        };
        let debug_str = format!("{cfg:?}");
        assert!(!debug_str.contains("SECRET_TG_TOKEN"));
        assert!(!debug_str.contains("fish-secret-key"));
        assert!(!debug_str.contains("tg-api-hash-secret"));
        assert!(!debug_str.contains("wh-secret"));
        assert!(!debug_str.contains("qq-secret"));
        assert!(debug_str.contains("[REDACTED]"));
    }

    #[test]
    fn env_overrides_apply_when_config_file_exists_and_trim_whitelists() {
        let dir = std::env::temp_dir().join(format!("agygram_cfg_env_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            r#"
bot_token = "YOUR_TELEGRAM_BOT_TOKEN"
qq_allowed_openids = ["  OPENID_1  ", "  "]
qq_allowed_groups = [" GROUP_1 "]
"#,
        )
        .unwrap();

        let env_map: HashMap<&str, &str> = HashMap::from([
            ("AGYGRAM_BOT_TOKEN", "  tg-env-token  "),
            ("AGYGRAM_ALLOW_ALL_USERS", "YES"),
            ("HTTPS_PROXY", "socks5://127.0.0.1:1080"),
            ("FISH_API_KEY", "fish-from-env"),
            ("AGYGRAM_WEBHOOK_PORT", "9443"),
            ("AGYGRAM_QQ_GROUP_SESSION_MODE", "MEMBER"),
        ]);

        let cfg =
            Config::load_from_path_with_env(&path, |k| env_map.get(k).map(|v| (*v).to_string()))
                .expect("config should load with env overrides");

        assert_eq!(cfg.bot_token, "tg-env-token");
        assert!(cfg.allow_all_users);
        assert_eq!(cfg.proxy_url.as_deref(), Some("socks5://127.0.0.1:1080"));
        assert_eq!(cfg.fish_api_key.as_deref(), Some("fish-from-env"));
        assert_eq!(cfg.webhook_port, 9443);
        assert_eq!(cfg.qq_allowed_openids, vec!["OPENID_1"]);
        assert_eq!(cfg.qq_allowed_groups, vec!["GROUP_1"]);
        assert_eq!(cfg.qq_group_session_mode, "member");
        assert_eq!(cfg.qq_group_session_mode_enum(), QqGroupSessionMode::Member);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_only_load_works_without_config_file() {
        let missing = std::env::temp_dir().join("agygram_nonexistent_dir_check/config.toml");
        let env_map: HashMap<&str, &str> = HashMap::from([
            ("QQ_APP_ID", "102857208"),
            ("QQ_APP_SECRET", "qq-sec"),
            ("AGYGRAM_QQ_ALLOW_ALL_GROUPS", "true"),
        ]);

        let cfg =
            Config::load_from_path_with_env(&missing, |k| env_map.get(k).map(|v| (*v).to_string()))
                .expect("QQ env-only config should load");

        assert!(cfg.has_qq());
        assert!(!cfg.has_telegram());
        assert!(cfg.qq_allow_all_groups);
        assert!(
            !missing.parent().unwrap().exists(),
            "loading missing config must not create dirs"
        );
    }

    #[test]
    fn qq_user_whitelist_wins_over_allow_all() {
        let strict =
            parse("bot_token = \"t\"\nqq_allowed_openids = [\"USER_A\"]\nallow_all_users = true\n");
        assert!(strict.is_qq_user_allowed("USER_A"));
        assert!(
            !strict.is_qq_user_allowed("USER_B"),
            "explicit qq_allowed_openids must win over allow_all_users"
        );

        let open = parse("bot_token = \"t\"\nallow_all_users = true\n");
        assert!(open.is_qq_user_allowed("ANYONE"));

        let locked = parse("bot_token = \"t\"\n");
        assert!(!locked.is_qq_user_allowed("ANYONE"));
    }

    #[test]
    fn qq_admin_explicit_and_compat_fallback() {
        // Explicit qq_admin_openids takes precedence over qq_allowed_openids.
        let explicit = parse(
            r#"
bot_token = "t"
qq_allowed_openids = ["USER_1", "ADMIN_1"]
qq_admin_openids = ["ADMIN_1"]
qq_allowed_groups = ["GRP_1"]
"#,
        );
        assert!(explicit.is_qq_admin("ADMIN_1"));
        assert!(!explicit.is_qq_admin("USER_1"));
        assert!(!explicit.is_qq_admin("GRP_1"));
        assert!(!explicit.is_qq_admin(""));

        // Compat fallback: when qq_admin_openids is empty, C2C entries in qq_allowed_openids
        // that are not in qq_allowed_groups are treated as admins.
        let compat = parse(
            r#"
bot_token = "t"
qq_allowed_openids = ["USER_1", "GRP_LEGACY"]
qq_allowed_groups = ["GRP_LEGACY"]
"#,
        );
        assert!(compat.is_qq_admin("USER_1"));
        assert!(!compat.is_qq_admin("GRP_LEGACY"));
        assert!(!compat.is_qq_admin("STRANGER"));
    }

    #[test]
    fn new_v1_8_defaults_env_overrides_and_executor_backend_normalization() {
        let def = Config::default();
        assert_eq!(def.idle_timeout_secs, 420);
        assert_eq!(def.max_concurrent_agy, 2);
        assert_eq!(def.executor_backend, "persistent");
        assert_eq!(def.executor_backend_enum(), ExecutorBackend::Persistent);
        assert!(def.use_persistent_backend());
        assert!(!def.use_acp_backend());
        assert_eq!(def.persistent_idle_timeout_secs, 360);
        assert_eq!(def.acp_idle_timeout_secs, 300);
        assert_eq!(def.auto_compact_threshold_tokens, 160_000);
        assert_eq!(def.auto_compact_idle_decay_secs, 1800);
        assert_eq!(def.auto_compact_idle_threshold_tokens, 95_000);
        assert_eq!(def.qq_default_model, None);
        assert_eq!(def.qq_default_effort.as_deref(), Some("medium"));
        assert_eq!(def.effective_qq_effort(), "medium");
        assert!(def.qq_admin_openids.is_empty());
        assert_eq!(def.qq_group_memory_file, None);
        assert_eq!(def.qq_markdown_enabled, None);
        assert!(def.qq_defang_urls);
        assert!(def.auto_cleanup_conversations);

        let dir = std::env::temp_dir().join(format!("agygram_cfg_v18_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            r#"
bot_token = "tg-tok"
ack_reactions = true
executor_timeout_secs = 300
executor_backend = "invalid-backend"
"#,
        )
        .unwrap();

        // Invalid backend normalizes back to "persistent", and deprecated keys load cleanly.
        let cfg = Config::load_from_path_with_env(&path, |_| None).expect("config should load");
        assert_eq!(cfg.executor_backend, "persistent");
        assert!(cfg.use_persistent_backend());
        assert!(!cfg.use_acp_backend());
        assert_eq!(cfg.idle_timeout_secs, 420);
        assert_eq!(cfg.max_concurrent_agy, 2);

        // "stream-json" alias normalizes to "persistent".
        let alias_env: HashMap<&str, &str> = HashMap::from([
            ("AGYGRAM_EXECUTOR_BACKEND", "stream-json"),
            ("AGYGRAM_PERSISTENT_IDLE_TIMEOUT_SECS", "240"),
            ("AGYGRAM_AUTO_COMPACT_IDLE_DECAY_SECS", "900"),
            ("AGYGRAM_AUTO_COMPACT_IDLE_THRESHOLD_TOKENS", "100000"),
            ("AGYGRAM_QQ_DEFAULT_MODEL", "flash"),
            ("AGYGRAM_QQ_DEFAULT_EFFORT", ""),
        ]);
        let cfg_alias =
            Config::load_from_path_with_env(&path, |k| alias_env.get(k).map(|v| (*v).to_string()))
                .expect("stream-json alias config should load");
        assert_eq!(cfg_alias.executor_backend, "persistent");
        assert_eq!(
            cfg_alias.executor_backend_enum(),
            ExecutorBackend::Persistent
        );
        assert_eq!(cfg_alias.persistent_idle_timeout_secs, 240);
        assert_eq!(cfg_alias.auto_compact_idle_decay_secs, 900);
        assert_eq!(cfg_alias.auto_compact_idle_threshold_tokens, 100_000);
        assert_eq!(
            cfg_alias.qq_default_model.as_deref(),
            Some("gemini-3.8-flash-high")
        );
        assert_eq!(cfg_alias.effective_qq_model(), "gemini-3.8-flash-high");
        assert_eq!(cfg_alias.qq_default_effort, None);
        assert_eq!(cfg_alias.effective_qq_effort(), "high");

        // Env overrides apply to ACP / Print and concurrency fields.
        let env_map: HashMap<&str, &str> = HashMap::from([
            ("AGYGRAM_MAX_CONCURRENT_AGY", "0"),
            ("AGYGRAM_QQ_ADMIN_OPENIDS", " ADMIN_A , ADMIN_B "),
            ("AGYGRAM_EXECUTOR_BACKEND", "ACP"),
            ("AGYGRAM_ACP_IDLE_TIMEOUT_SECS", "600"),
            ("AGYGRAM_QQ_DEFAULT_EFFORT", "LOW"),
        ]);
        let cfg_env =
            Config::load_from_path_with_env(&path, |k| env_map.get(k).map(|v| (*v).to_string()))
                .expect("config with env overrides should load");
        assert_eq!(cfg_env.max_concurrent_agy, 0);
        assert_eq!(cfg_env.qq_admin_openids, vec!["ADMIN_A", "ADMIN_B"]);
        assert_eq!(cfg_env.executor_backend, "acp");
        assert!(cfg_env.use_acp_backend());
        assert!(!cfg_env.use_persistent_backend());
        assert_eq!(cfg_env.acp_idle_timeout_secs, 600);
        assert_eq!(cfg_env.qq_default_effort.as_deref(), Some("low"));
        assert_eq!(cfg_env.effective_qq_effort(), "low");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_dir_resolves_custom_path_parent_or_default() {
        assert_eq!(
            Config::config_dir_from_custom_path(Some("/srv/agygram/prod/config.toml")),
            PathBuf::from("/srv/agygram/prod")
        );
        assert_eq!(
            Config::config_dir_from_custom_path(Some("config.toml")),
            PathBuf::from(".")
        );
        let default_dir = Config::config_dir_from_custom_path(None);
        assert!(default_dir.ends_with(".config/agygram"));
    }
}
