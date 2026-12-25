use super::formatter::{QqFormatter, defang_qq_urls};
#[cfg(test)]
use super::types::UploadMediaRequest;
use super::types::{
    GatewayResponse, MarkdownPayload, MediaPayload, MessageResponse, QqApiErrorResponse,
    QqMediaFileType, QqMessageType, SendMessageRequest, TokenRequest, TokenResponse,
    UploadMediaResponse, parse_qq_api_error,
};
use anyhow::{Context, Result};
use bytes::Bytes;
use reqwest::header::{CONTENT_TYPE, RETRY_AFTER};
use std::borrow::Cow;
use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

const DEFAULT_TOKEN_BASE: &str = "https://bots.qq.com";
const DEFAULT_API_BASE: &str = "https://api.sgroup.qq.com";
const JSON_API_TIMEOUT: Duration = Duration::from_secs(20);
const MEDIA_TRANSFER_TIMEOUT: Duration = Duration::from_secs(90);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TOKEN_REFRESH_MARGIN_SECS: u64 = 300;
/// Once QQ rejects `msg_type=2` (Markdown) due to lack of permission and plain-text fallback
/// succeeds, skip redundant Markdown round-trips for this window before re-probing.
const MARKDOWN_DISABLE_TTL: Duration = Duration::from_secs(24 * 3600);
/// Short-lived cache after QQ rejects a `msg_type=0` reply due to URL restrictions so subsequent
/// replies pre-defang URLs in a single RTT without hitting redundant rejections.
const URLS_BLOCKED_TTL: Duration = Duration::from_secs(600);
const DOWNLOAD_MAX_RETRIES: usize = 2;
const DOWNLOAD_RETRY_BACKOFF: Duration = Duration::from_millis(400);
/// Bounded idempotent retries for transient 429/502/503/504 and transport blips on passive
/// replies (preserving `(msg_id, msg_seq)`) and `/files` media uploads (`srv_send_msg: false`).
const API_MAX_RETRIES: usize = 2;
const API_RETRY_BACKOFF: Duration = Duration::from_millis(300);
const API_MAX_RETRY_AFTER: Duration = Duration::from_secs(2);
/// Multiple of 3 bytes (48 KiB) so streaming base64 file reads stay aligned with minimal RAM.
const MEDIA_STREAM_CHUNK_BYTES: usize = 48 * 1024;

/// QQ's direct-upload ceiling for `file_data`. Base64 expands the body ~4/3, but the platform
/// applies the 5 MB cap to the decoded payload.
pub(crate) const MAX_DIRECT_MEDIA_BYTES: u64 = 5 * 1024 * 1024;

static MSG_SEQ_COUNTER: OnceLock<AtomicU64> = OnceLock::new();
static DOWNLOAD_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static MISSING_REF_IDX_WARN_SECS: AtomicU64 = AtomicU64::new(0);

/// RAII cleanup guard for atomic attachment download temp files so cancellation or panics
/// never leave partial files behind.
struct DownloadTempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl DownloadTempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DownloadTempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Routing target for QQ Bot REST API calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QqTarget<'a> {
    C2c(&'a str),
    Group(&'a str),
}

impl<'a> QqTarget<'a> {
    #[inline]
    #[must_use]
    pub(crate) const fn kind_label(self) -> &'static str {
        match self {
            Self::C2c(_) => "C2C",
            Self::Group(_) => "Group",
        }
    }

    #[must_use]
    pub(crate) fn scope_key(self) -> String {
        match self {
            Self::C2c(openid) => format!("c2c:{}", openid.trim()),
            Self::Group(group_openid) => format!("grp:{}", group_openid.trim()),
        }
    }

    #[must_use]
    pub(crate) fn messages_url(self, api_base: &str) -> String {
        match self {
            Self::C2c(openid) => format!("{api_base}/v2/users/{openid}/messages"),
            Self::Group(group_openid) => format!("{api_base}/v2/groups/{group_openid}/messages"),
        }
    }

    #[must_use]
    pub(crate) fn files_url(self, api_base: &str) -> String {
        match self {
            Self::C2c(openid) => format!("{api_base}/v2/users/{openid}/files"),
            Self::Group(group_openid) => format!("{api_base}/v2/groups/{group_openid}/files"),
        }
    }

    #[must_use]
    pub(crate) fn delete_message_url(self, api_base: &str, message_id: &str) -> String {
        match self {
            Self::C2c(openid) => format!("{api_base}/v2/users/{openid}/messages/{message_id}"),
            Self::Group(group_openid) => {
                format!("{api_base}/v2/groups/{group_openid}/messages/{message_id}")
            }
        }
    }
}

#[derive(Clone)]
struct CachedToken {
    token: String,
    auth_header: String,
    expires_at: Instant,
}

#[derive(Clone)]
pub(crate) struct QqClient {
    http: reqwest::Client,
    app_id: String,
    app_secret: String,
    token_base_url: String,
    api_base_url: String,
    json_timeout: Duration,
    media_timeout: Duration,
    token_cache: Arc<RwLock<Option<CachedToken>>>,
    token_refresh_lock: Arc<Mutex<()>>,
    markdown_override: Arc<RwLock<Option<bool>>>,
    markdown_disabled_until: Arc<RwLock<Option<Instant>>>,
    defang_urls: Arc<AtomicBool>,
    urls_blocked_until: Arc<RwLock<Option<Instant>>>,
}

impl fmt::Debug for QqClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QqClient")
            .field("app_id", &self.app_id)
            .field("app_secret", &"[REDACTED]")
            .field("token_base_url", &self.token_base_url)
            .field("api_base_url", &self.api_base_url)
            .field("token_cache", &"[REDACTED]")
            .finish()
    }
}

impl QqClient {
    pub(crate) fn new(app_id: String, app_secret: String, proxy_url: Option<&str>) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(8)
            .tcp_keepalive(Duration::from_secs(60))
            .tcp_nodelay(true);

        if let Some(proxy) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
            builder = builder.proxy(reqwest::Proxy::all(proxy)?);
        }

        let http = builder
            .build()
            .context("Failed to build HTTP client for QQ API")?;

        let token_base_url = std::env::var("QQBOT_TOKEN_BASE_URL")
            .unwrap_or_else(|_| DEFAULT_TOKEN_BASE.to_string())
            .trim_end_matches('/')
            .to_string();

        let api_base_url = std::env::var("QQBOT_BASE_URL")
            .unwrap_or_else(|_| DEFAULT_API_BASE.to_string())
            .trim_end_matches('/')
            .to_string();

        Ok(Self {
            http,
            app_id,
            app_secret,
            token_base_url,
            api_base_url,
            json_timeout: JSON_API_TIMEOUT,
            media_timeout: MEDIA_TRANSFER_TIMEOUT,
            token_cache: Arc::new(RwLock::new(None)),
            token_refresh_lock: Arc::new(Mutex::new(())),
            markdown_override: Arc::new(RwLock::new(None)),
            markdown_disabled_until: Arc::new(RwLock::new(None)),
            defang_urls: Arc::new(AtomicBool::new(true)),
            urls_blocked_until: Arc::new(RwLock::new(None)),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        app_id: impl Into<String>,
        app_secret: impl Into<String>,
        token_base_url: impl Into<String>,
        api_base_url: impl Into<String>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .expect("test HTTP client must build");
        Self {
            http,
            app_id: app_id.into(),
            app_secret: app_secret.into(),
            token_base_url: token_base_url.into().trim_end_matches('/').to_string(),
            api_base_url: api_base_url.into().trim_end_matches('/').to_string(),
            json_timeout: Duration::from_secs(5),
            media_timeout: Duration::from_secs(5),
            token_cache: Arc::new(RwLock::new(None)),
            token_refresh_lock: Arc::new(Mutex::new(())),
            markdown_override: Arc::new(RwLock::new(None)),
            markdown_disabled_until: Arc::new(RwLock::new(None)),
            defang_urls: Arc::new(AtomicBool::new(true)),
            urls_blocked_until: Arc::new(RwLock::new(None)),
        }
    }

    /// Configures an explicit override for QQ `msg_type=2` Markdown replies (`Some(false)` skips
    /// probing completely; `Some(true)` prefers Markdown; `None` auto-probes with 24h fallback).
    pub(crate) fn configure_markdown_override(&self, enabled: Option<bool>) {
        let mut guard = match self.markdown_override.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = enabled;
    }

    /// Enables or disables automatic URL defanging & retry on QQ `msg_type=0` URL rejections.
    pub(crate) fn configure_defang_urls(&self, enabled: bool) {
        self.defang_urls.store(enabled, Ordering::Relaxed);
    }

    #[inline]
    #[must_use]
    pub(crate) fn defang_urls_enabled(&self) -> bool {
        self.defang_urls.load(Ordering::Relaxed)
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_markdown_disabled(&self) -> bool {
        let override_val = match self.markdown_override.read() {
            Ok(g) => *g,
            Err(poisoned) => *poisoned.into_inner(),
        };
        match override_val {
            Some(false) => return true,
            Some(true) => return false,
            None => {}
        }
        let guard = match self.markdown_disabled_until.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.is_some_and(|until| Instant::now() < until)
    }

    #[inline]
    fn is_urls_blocked(&self) -> bool {
        let guard = match self.urls_blocked_until.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.is_some_and(|until| Instant::now() < until)
    }

    fn mark_urls_blocked(&self) {
        let mut guard = match self.urls_blocked_until.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let was_active = guard.is_some_and(|until| Instant::now() < until);
        *guard = Some(Instant::now() + URLS_BLOCKED_TTL);
        if !was_active {
            info!(
                cooldown_secs = URLS_BLOCKED_TTL.as_secs(),
                "QQ msg_type=0 URLs blocked; caching short-lived pre-defang fast path"
            );
        }
    }

    fn mark_markdown_disabled(&self) {
        let mut guard = match self.markdown_disabled_until.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let was_active = guard.is_some_and(|until| Instant::now() < until);
        *guard = Some(Instant::now() + MARKDOWN_DISABLE_TTL);
        if !was_active {
            info!(
                cooldown_secs = MARKDOWN_DISABLE_TTL.as_secs(),
                "QQ Markdown (msg_type=2) unsupported; caching plain-text fast path"
            );
        }
    }

    #[inline]
    fn read_cached_token(&self) -> Option<CachedToken> {
        let guard = match self.token_cache.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard
            .as_ref()
            .filter(|cached| Instant::now() < cached.expires_at)
            .cloned()
    }

    fn store_cached_token(&self, cached: CachedToken) {
        let mut guard = match self.token_cache.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = Some(cached);
    }

    pub(crate) fn invalidate_token(&self, stale_token: &str) {
        let mut guard = match self.token_cache.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.as_ref().is_some_and(|c| c.token == stale_token) {
            *guard = None;
        }
    }

    pub(crate) fn invalidate_auth_header(&self, stale_auth_header: &str) {
        let mut guard = match self.token_cache.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard
            .as_ref()
            .is_some_and(|c| c.auth_header == stale_auth_header)
        {
            *guard = None;
        }
    }

    /// Fetches a valid cached token + preformatted `"QQBot <token>"` header, refreshing via a
    /// single-flight mutex without holding any lock across network `.await`.
    async fn get_cached_token(&self) -> Result<CachedToken> {
        if let Some(cached) = self.read_cached_token() {
            return Ok(cached);
        }

        let _refresh_guard = self.token_refresh_lock.lock().await;
        if let Some(cached) = self.read_cached_token() {
            return Ok(cached);
        }

        let url = format!("{}/app/getAppAccessToken", self.token_base_url);
        debug!(url = %url, "Requesting QQ Bot AccessToken");

        let body = TokenRequest {
            app_id: &self.app_id,
            client_secret: &self.app_secret,
        };

        let resp = self
            .http
            .post(&url)
            .timeout(self.json_timeout)
            .json(&body)
            .send()
            .await
            .context("Failed to send getAppAccessToken request")?;

        let status = resp.status();
        let text = read_response_text(resp, "getAppAccessToken").await;

        if !status.is_success() {
            anyhow::bail!(
                "Failed to get QQ Bot access_token: HTTP {} - {}",
                status,
                text
            );
        }

        let parsed: TokenResponse = serde_json::from_str(&text).with_context(|| {
            format!(
                "Failed to parse getAppAccessToken response JSON ({} bytes, keys: [{}])",
                text.len(),
                json_keys_preview(&text)
            )
        })?;
        if parsed.access_token.trim().is_empty() {
            anyhow::bail!("QQ getAppAccessToken returned an empty access_token");
        }

        let valid_duration = compute_token_valid_duration(parsed.expires_in);
        let auth_header = format!("QQBot {}", parsed.access_token);
        let cached = CachedToken {
            token: parsed.access_token,
            auth_header,
            expires_at: Instant::now() + valid_duration,
        };

        self.store_cached_token(cached.clone());
        debug!(
            expires_in_secs = parsed.expires_in,
            cached_secs = valid_duration.as_secs(),
            "QQ Bot AccessToken acquired successfully"
        );

        Ok(cached)
    }

    /// Returns the preformatted `"QQBot <token>"` authorization header string.
    pub(crate) async fn get_auth_header(&self) -> Result<String> {
        Ok(self.get_cached_token().await?.auth_header)
    }

    async fn execute_authorized<F>(
        &self,
        context_label: &str,
        mut make_req: F,
    ) -> std::result::Result<AuthorizedResponse, AuthorizedRequestError>
    where
        F: FnMut(&str) -> reqwest::RequestBuilder,
    {
        let cached = self
            .get_cached_token()
            .await
            .map_err(AuthorizedRequestError::Token)?;
        let resp = make_req(&cached.auth_header)
            .send()
            .await
            .map_err(AuthorizedRequestError::Transport)?;
        let status = resp.status();
        let retry_after = parse_retry_after_header(&resp);
        let body = read_response_text(resp, context_label).await;

        if status == reqwest::StatusCode::UNAUTHORIZED {
            let (is_token_err, qq_code) = classify_401_token_error(&body);
            if is_token_err {
                warn!(
                    context = context_label,
                    qq_code = ?qq_code,
                    "QQ API returned 401 token error; invalidating cached token and retrying once"
                );
                self.invalidate_token(&cached.token);
                let fresh = self
                    .get_cached_token()
                    .await
                    .map_err(AuthorizedRequestError::Token)?;
                let retry_resp = make_req(&fresh.auth_header)
                    .send()
                    .await
                    .map_err(AuthorizedRequestError::Transport)?;
                let retry_status = retry_resp.status();
                let retry_after_2 = parse_retry_after_header(&retry_resp);
                let retry_body = read_response_text(retry_resp, context_label).await;
                return Ok(AuthorizedResponse {
                    status: retry_status,
                    body: retry_body,
                    retry_after: retry_after_2,
                });
            }

            if qq_code == Some(11_298) {
                error!(
                    context = context_label,
                    qq_code = 11_298,
                    error_body = %body,
                    "QQ API returned 401 IP whitelist rejection (11298); keeping cached token and skipping 401 retry"
                );
            } else {
                warn!(
                    context = context_label,
                    qq_code = ?qq_code,
                    error_body = %body,
                    "QQ API returned non-token 401 error; keeping cached token and skipping 401 retry"
                );
            }
        }

        Ok(AuthorizedResponse {
            status,
            body,
            retry_after,
        })
    }

    /// Queries the QQ Open Platform for the WSS Gateway URL.
    pub(crate) async fn get_gateway_url(&self) -> Result<String> {
        let url = format!("{}/gateway/bot", self.api_base_url);
        let resp = self
            .execute_authorized("get_gateway_url", |auth| {
                self.http
                    .get(&url)
                    .timeout(self.json_timeout)
                    .header("Authorization", auth)
            })
            .await
            .map_err(AuthorizedRequestError::into_anyhow)
            .context("Failed to request QQ WebSocket gateway URL")?;

        if !resp.status.is_success() {
            anyhow::bail!(
                "Failed to get gateway URL: HTTP {} - {}",
                resp.status,
                resp.body
            );
        }

        let parsed: GatewayResponse = serde_json::from_str(&resp.body).with_context(|| {
            format!(
                "Failed to parse gateway response JSON ({} bytes, keys: [{}])",
                resp.body.len(),
                json_keys_preview(&resp.body)
            )
        })?;

        Ok(parsed.url)
    }

    async fn post_message_once(
        &self,
        url: &str,
        target: QqTarget<'_>,
        payload: OutgoingPayload<'_>,
        passive_msg_id: Option<&str>,
    ) -> Result<PostOutcome> {
        let passive_id = passive_msg_id.map(str::trim).filter(|id| !id.is_empty());
        let (msg_type, content, markdown, media, context_label) = match payload {
            OutgoingPayload::Text(text) => {
                (QqMessageType::Text, text, None, None, "send_message(plain)")
            }
            OutgoingPayload::Markdown(md) => (
                QqMessageType::Markdown,
                "",
                Some(MarkdownPayload { content: md }),
                None,
                "send_message(markdown)",
            ),
            OutgoingPayload::Media(file_info) => (
                QqMessageType::Media,
                " ",
                None,
                Some(MediaPayload { file_info }),
                "send_rich_media_message",
            ),
        };
        // Fix `msg_seq` once before any transient retries so QQ deduplicates safely within its
        // 5-minute passive reply window.
        let msg_seq = passive_id.map(|_| next_msg_seq());
        let req = SendMessageRequest {
            content,
            msg_type: msg_type.as_u8(),
            msg_id: passive_id,
            msg_seq,
            markdown,
            media,
        };
        let body_bytes = Bytes::from(serde_json::to_vec(&req).with_context(|| {
            format!(
                "Failed to serialize QQ {} {}",
                target.kind_label(),
                context_label
            )
        })?);

        for attempt in 0..=API_MAX_RETRIES {
            let res = self
                .execute_authorized(context_label, |auth| {
                    self.http
                        .post(url)
                        .timeout(self.json_timeout)
                        .header("Authorization", auth)
                        .header(CONTENT_TYPE, "application/json")
                        .body(body_bytes.clone())
                })
                .await;

            match res {
                Ok(resp) => {
                    if resp.status.is_success() {
                        return Ok(PostOutcome::Sent(parse_message_response(
                            &resp.body,
                            context_label,
                        )));
                    }
                    if attempt < API_MAX_RETRIES
                        && is_retryable_api_status(resp.status)
                        && (passive_id.is_some()
                            || resp.status == reqwest::StatusCode::TOO_MANY_REQUESTS)
                    {
                        let backoff = resp
                            .retry_after
                            .unwrap_or_else(|| API_RETRY_BACKOFF * (attempt as u32 + 1));
                        warn!(
                            target = target.kind_label(),
                            context = context_label,
                            status = %resp.status,
                            ?msg_seq,
                            attempt = attempt + 1,
                            max_attempts = API_MAX_RETRIES + 1,
                            backoff_ms = backoff.as_millis(),
                            "QQ send returned transient HTTP status; retrying with identical msg_seq"
                        );
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    return Ok(PostOutcome::Rejected {
                        status: resp.status,
                        body: resp.body,
                        passive_exhausted: false,
                    });
                }
                Err(AuthorizedRequestError::Transport(err)) => {
                    if attempt < API_MAX_RETRIES
                        && is_retryable_post_error(&err, passive_id.is_some())
                    {
                        let backoff = API_RETRY_BACKOFF * (attempt as u32 + 1);
                        warn!(
                            target = target.kind_label(),
                            context = context_label,
                            ?msg_seq,
                            attempt = attempt + 1,
                            max_attempts = API_MAX_RETRIES + 1,
                            backoff_ms = backoff.as_millis(),
                            error = %err,
                            "QQ send hit transient transport error; retrying with identical msg_seq"
                        );
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    return Err(err).with_context(|| {
                        format!(
                            "Failed to send QQ {} {}",
                            target.kind_label(),
                            context_label
                        )
                    });
                }
                Err(AuthorizedRequestError::Token(err)) => {
                    return Err(err).with_context(|| {
                        format!(
                            "Failed to send QQ {} {}",
                            target.kind_label(),
                            context_label
                        )
                    });
                }
            }
        }

        anyhow::bail!(
            "Failed to send QQ {} {} after retries",
            target.kind_label(),
            context_label
        )
    }

    async fn post_message_with_proactive_retry(
        &self,
        target: QqTarget<'_>,
        payload: OutgoingPayload<'_>,
        msg_id: &str,
    ) -> Result<PostOutcome> {
        let url = target.messages_url(&self.api_base_url);
        let outcome = self
            .post_message_once(&url, target, payload, Some(msg_id))
            .await?;

        if let PostOutcome::Rejected { ref body, .. } = outcome
            && !msg_id.trim().is_empty()
            && let Some(api_err) = parse_qq_api_error(body)
            && api_err.is_passive_reply_limit()
        {
            warn!(
                target = target.kind_label(),
                api_message = api_err.message.as_deref().unwrap_or(""),
                "QQ passive reply limit or TTL exceeded (40034128); retrying once as proactive message"
            );
            return match self.post_message_once(&url, target, payload, None).await? {
                PostOutcome::Sent(meta) => Ok(PostOutcome::Sent(meta)),
                PostOutcome::Rejected { status, body, .. } => Ok(PostOutcome::Rejected {
                    status,
                    body,
                    passive_exhausted: true,
                }),
            };
        }

        Ok(outcome)
    }

    /// Sends a plain-text passive reply directly (`msg_type=0`), skipping any Markdown probe RTT.
    /// When `defang_urls` is enabled and QQ rejects the reply due to URL restrictions, automatically
    /// defangs URLs and retries once with a fresh `msg_seq`, caching the URL block briefly.
    pub(crate) async fn send_plain_message_with_meta(
        &self,
        target: QqTarget<'_>,
        plain_text: &str,
        msg_id: &str,
    ) -> Result<MessageResponse> {
        let plain_slice = if plain_text.trim().is_empty() {
            " "
        } else {
            plain_text
        };

        let defang_enabled = self.defang_urls_enabled();
        let (initial_text, already_defanged): (Cow<'_, str>, bool) =
            if defang_enabled && self.is_urls_blocked() {
                let defanged = defang_qq_urls(plain_slice);
                if defanged != plain_slice {
                    (Cow::Owned(defanged), true)
                } else {
                    (Cow::Borrowed(plain_slice), false)
                }
            } else {
                (Cow::Borrowed(plain_slice), false)
            };

        let first_outcome = self
            .post_message_with_proactive_retry(
                target,
                OutgoingPayload::Text(initial_text.as_ref()),
                msg_id,
            )
            .await?;

        let final_outcome = match first_outcome {
            PostOutcome::Sent(meta) => return Ok(meta),
            PostOutcome::Rejected {
                status,
                body,
                passive_exhausted,
            } => {
                if !passive_exhausted
                    && !already_defanged
                    && defang_enabled
                    && is_url_not_allowed_error(&body)
                {
                    let defanged = defang_qq_urls(plain_slice);
                    if defanged != plain_slice {
                        self.mark_urls_blocked();
                        warn!(
                            target = target.kind_label(),
                            status = %status,
                            error_body = %body,
                            "QQ rejected plain message due to URL restriction; defanging URLs and retrying once"
                        );
                        self.post_message_with_proactive_retry(
                            target,
                            OutgoingPayload::Text(&defanged),
                            msg_id,
                        )
                        .await?
                    } else {
                        PostOutcome::Rejected {
                            status,
                            body,
                            passive_exhausted,
                        }
                    }
                } else {
                    PostOutcome::Rejected {
                        status,
                        body,
                        passive_exhausted,
                    }
                }
            }
        };

        match final_outcome {
            PostOutcome::Sent(meta) => Ok(meta),
            PostOutcome::Rejected {
                status,
                body,
                passive_exhausted,
            } => {
                warn!(
                    target = target.kind_label(),
                    status = %status,
                    passive_exhausted,
                    error_body = %body,
                    "QQ send_plain_message failed"
                );
                if passive_exhausted {
                    anyhow::bail!(
                        "QQ send_message ({}) failed after passive limit (40034128) and proactive rejection: HTTP {} - {}",
                        target.kind_label(),
                        status,
                        body
                    );
                }
                anyhow::bail!(
                    "QQ send_message ({}) failed: HTTP {} - {}",
                    target.kind_label(),
                    status,
                    body
                );
            }
        }
    }

    /// Sends a plain-text passive reply directly (`msg_type=0`) and returns its message ID.
    #[cfg(test)]
    pub(crate) async fn send_plain_message(
        &self,
        target: QqTarget<'_>,
        plain_text: &str,
        msg_id: &str,
    ) -> Result<Option<String>> {
        self.send_plain_message_with_meta(target, plain_text, msg_id)
            .await
            .map(|m| m.id)
    }

    /// Sends a passive reply and returns full [`MessageResponse`] metadata (`id` + `ext_info.ref_idx`).
    pub(crate) async fn send_message_with_meta(
        &self,
        target: QqTarget<'_>,
        formatted_markdown: &str,
        msg_id: &str,
    ) -> Result<MessageResponse> {
        let mut markdown_unsupported = false;
        let mut fallback_msg_id = msg_id;

        if !self.is_markdown_disabled() {
            match self
                .post_message_with_proactive_retry(
                    target,
                    OutgoingPayload::Markdown(formatted_markdown),
                    msg_id,
                )
                .await?
            {
                PostOutcome::Sent(meta) => return Ok(meta),
                PostOutcome::Rejected {
                    status,
                    body,
                    passive_exhausted,
                } => {
                    let is_md_unsupported = is_markdown_unsupported_rejection(status, &body);
                    if passive_exhausted {
                        // The passive `msg_id` already hit `40034128` and the proactive attempt also
                        // failed. Never re-probe the exhausted `msg_id` with plain text.
                        if is_proactive_permission_error(&body) || !is_md_unsupported {
                            warn!(
                                target = target.kind_label(),
                                status = %status,
                                error_body = %body,
                                "QQ passive msg_id exhausted (40034128) and proactive fallback rejected; aborting without duplicate plain retry"
                            );
                            anyhow::bail!(
                                "QQ send_message ({}) failed after passive limit (40034128) and proactive rejection: HTTP {} - {}",
                                target.kind_label(),
                                status,
                                body
                            );
                        }
                        // Proactive Markdown rejected specifically because Markdown is unsupported;
                        // fall back to proactive plain text (empty msg_id) without hitting 40034128 again.
                        fallback_msg_id = "";
                        markdown_unsupported = true;
                        debug!(
                            target = target.kind_label(),
                            status = %status,
                            error_body = %body,
                            "QQ proactive markdown unsupported after passive exhaustion; falling back to proactive plain text"
                        );
                    } else if is_proactive_permission_error(&body) {
                        warn!(
                            target = target.kind_label(),
                            status = %status,
                            error_body = %body,
                            "QQ proactive message rejected (40034105); skipping plain fallback"
                        );
                        anyhow::bail!(
                            "QQ send_message ({}) proactive message rejected: HTTP {} - {}",
                            target.kind_label(),
                            status,
                            body
                        );
                    } else if is_content_violation_error(&body) {
                        warn!(
                            target = target.kind_label(),
                            status = %status,
                            error_body = %body,
                            "QQ content filter rejected message (40034006); skipping redundant plain-text retry"
                        );
                        anyhow::bail!(
                            "QQ send_message ({}) content violation: HTTP {} - {}",
                            target.kind_label(),
                            status,
                            body
                        );
                    } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                        warn!(
                            target = target.kind_label(),
                            status = %status,
                            error_body = %body,
                            "QQ API rate limited (429); skipping plain fallback and keeping Markdown enabled"
                        );
                        anyhow::bail!(
                            "QQ send_message ({}) rate limited: HTTP {} - {}",
                            target.kind_label(),
                            status,
                            body
                        );
                    } else {
                        markdown_unsupported = is_md_unsupported;
                        debug!(
                            target = target.kind_label(),
                            status = %status,
                            markdown_unsupported,
                            error_body = %body,
                            "QQ markdown message rejected; falling back to plain text"
                        );
                    }
                }
            }
        }

        let plain_content = QqFormatter::formatted_to_plain_text(formatted_markdown);
        let meta = self
            .send_plain_message_with_meta(target, &plain_content, fallback_msg_id)
            .await?;
        if markdown_unsupported {
            self.mark_markdown_disabled();
        }
        Ok(meta)
    }

    /// Sends a passive reply to either a C2C user or a Group.
    #[cfg(test)]
    pub(crate) async fn send_message(
        &self,
        target: QqTarget<'_>,
        formatted_markdown: &str,
        msg_id: &str,
    ) -> Result<Option<String>> {
        self.send_message_with_meta(target, formatted_markdown, msg_id)
            .await
            .map(|m| m.id)
    }

    /// Streams a message attachment (image/file) into `dest`, enforcing `max_bytes` per chunk
    /// before buffering into RAM and cleaning up partial files on failure. Retries up to
    /// [`DOWNLOAD_MAX_RETRIES`] times on transient network/timeout/5xx errors.
    pub(crate) async fn download_attachment(
        &self,
        url: &str,
        dest: &Path,
        max_bytes: u64,
    ) -> Result<u64> {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            anyhow::bail!("unsupported attachment URL: {url}");
        }

        for attempt in 0..=DOWNLOAD_MAX_RETRIES {
            let mut resp = match self.http.get(url).timeout(self.media_timeout).send().await {
                Ok(r) => r,
                Err(err) => {
                    if attempt < DOWNLOAD_MAX_RETRIES && is_retryable_download_error(&err) {
                        let backoff = DOWNLOAD_RETRY_BACKOFF * (attempt as u32 + 1);
                        warn!(
                            attempt = attempt + 1,
                            max_attempts = DOWNLOAD_MAX_RETRIES + 1,
                            backoff_ms = backoff.as_millis(),
                            error = %err,
                            "QQ attachment request failed transiently; retrying"
                        );
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    return Err(err).context("Failed to download QQ attachment");
                }
            };

            let status = resp.status();
            if !status.is_success() {
                if attempt < DOWNLOAD_MAX_RETRIES && is_retryable_download_status(status) {
                    let backoff = DOWNLOAD_RETRY_BACKOFF * (attempt as u32 + 1);
                    warn!(
                        attempt = attempt + 1,
                        max_attempts = DOWNLOAD_MAX_RETRIES + 1,
                        backoff_ms = backoff.as_millis(),
                        status = %status,
                        "QQ attachment download returned transient HTTP error; retrying"
                    );
                    tokio::time::sleep(backoff).await;
                    continue;
                }
                anyhow::bail!("QQ attachment download returned HTTP {status}");
            }
            if let Some(len) = resp.content_length()
                && len > max_bytes
            {
                anyhow::bail!("QQ attachment is {len} bytes, over the {max_bytes}-byte limit");
            }

            let dest_name = dest
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("attachment");
            let seq = DOWNLOAD_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = dest.with_file_name(format!(
                ".{dest_name}.dl-{}-{seq}.tmp",
                std::process::id()
            ));
            let mut tmp_guard = DownloadTempFileGuard::new(tmp_path.clone());

            let file = tokio::fs::File::create(&tmp_path).await.with_context(|| {
                format!(
                    "Failed to create temp attachment file {}",
                    tmp_path.display()
                )
            })?;
            let mut writer = BufWriter::new(file);
            let mut total: u64 = 0;

            let stream_res: std::result::Result<u64, DownloadStreamError> = async {
                loop {
                    let next = match resp.chunk().await {
                        Ok(chunk) => chunk,
                        Err(err) => return Err(DownloadStreamError::Network(err)),
                    };
                    let Some(chunk) = next else {
                        break;
                    };
                    let next_total = total.checked_add(chunk.len() as u64).ok_or_else(|| {
                        DownloadStreamError::Fatal(anyhow::anyhow!("QQ attachment size overflow"))
                    })?;
                    if next_total > max_bytes {
                        return Err(DownloadStreamError::Fatal(anyhow::anyhow!(
                            "QQ attachment is {next_total} bytes, over the {max_bytes}-byte limit"
                        )));
                    }
                    writer.write_all(&chunk).await.map_err(|err| {
                        DownloadStreamError::Fatal(
                            anyhow::Error::new(err).context(format!(
                                "Failed to write attachment to {}",
                                tmp_path.display()
                            )),
                        )
                    })?;
                    total = next_total;
                }
                writer.flush().await.map_err(|err| {
                    DownloadStreamError::Fatal(anyhow::Error::new(err).context(format!(
                        "Failed to flush attachment to {}",
                        tmp_path.display()
                    )))
                })?;
                Ok(total)
            }
            .await;

            match stream_res {
                Ok(bytes) => {
                    drop(writer);
                    tokio::fs::rename(&tmp_path, dest).await.with_context(|| {
                        format!(
                            "Failed to atomically rename downloaded attachment {} -> {}",
                            tmp_path.display(),
                            dest.display()
                        )
                    })?;
                    tmp_guard.disarm();
                    return Ok(bytes);
                }
                Err(DownloadStreamError::Network(err)) => {
                    drop(writer);
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    tmp_guard.disarm();
                    if attempt < DOWNLOAD_MAX_RETRIES {
                        let backoff = DOWNLOAD_RETRY_BACKOFF * (attempt as u32 + 1);
                        warn!(
                            attempt = attempt + 1,
                            max_attempts = DOWNLOAD_MAX_RETRIES + 1,
                            backoff_ms = backoff.as_millis(),
                            error = %err,
                            "QQ attachment body stream interrupted; retrying"
                        );
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    return Err(err).context("Failed to read QQ attachment body chunk");
                }
                Err(DownloadStreamError::Fatal(err)) => {
                    drop(writer);
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    tmp_guard.disarm();
                    return Err(err);
                }
            }
        }

        anyhow::bail!("Failed to download QQ attachment after retries")
    }

    /// Uploads a local media/document file (`file_data` base64, up to 5 MB) to QQ's `/files`
    /// endpoint (`srv_send_msg: false`) and returns the opaque `file_info` handle so callers can
    /// overlap upload latency with text delivery before posting `msg_type=7`.
    pub(crate) async fn upload_media_file(
        &self,
        target: QqTarget<'_>,
        path: &Path,
        file_type: QqMediaFileType,
    ) -> Result<String> {
        let fallback_name = match file_type {
            QqMediaFileType::Image => "image.png",
            QqMediaFileType::Video => "video.mp4",
            QqMediaFileType::Voice => "voice.mp3",
            QqMediaFileType::File => "file.bin",
        };
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(fallback_name);

        let meta = tokio::fs::metadata(path)
            .await
            .with_context(|| format!("Failed to stat media {}", path.display()))?;
        let file_len = meta.len();
        if file_len == 0 {
            anyhow::bail!("media {} is empty", path.display());
        }
        if file_len > MAX_DIRECT_MEDIA_BYTES {
            anyhow::bail!(
                "media {} is {file_len} bytes; QQ direct upload allows {MAX_DIRECT_MEDIA_BYTES}",
                path.display()
            );
        }

        let mut file = tokio::fs::File::open(path)
            .await
            .with_context(|| format!("Failed to open media {}", path.display()))?;

        // Stream file bytes directly into a single pre-sized JSON `Vec<u8>` -> `Bytes` buffer
        // without holding raw file bytes + base64 String + serde_json Vec simultaneously.
        let estimated_b64 = usize::try_from(file_len.div_ceil(3).saturating_mul(4)).unwrap_or(0);
        let mut json_buf = Vec::with_capacity(estimated_b64 + file_name.len() + 96);
        write_upload_json_prefix(&mut json_buf, file_type, Some(file_name))?;

        let mut read_buf = vec![0u8; MEDIA_STREAM_CHUNK_BYTES];
        let mut pending = 0usize;
        let mut total_read: u64 = 0;
        loop {
            let n = file
                .read(&mut read_buf[pending..])
                .await
                .with_context(|| format!("Failed to read media {}", path.display()))?;
            if n == 0 {
                break;
            }
            total_read = total_read.saturating_add(n as u64);
            if total_read > MAX_DIRECT_MEDIA_BYTES {
                anyhow::bail!(
                    "media {} grew beyond {MAX_DIRECT_MEDIA_BYTES} bytes during read",
                    path.display()
                );
            }
            let avail = pending + n;
            let full_len = (avail / 3) * 3;
            if full_len > 0 {
                base64_encode_into(&read_buf[..full_len], &mut json_buf);
            }
            let new_pending = avail - full_len;
            if new_pending > 0 {
                read_buf.copy_within(full_len..avail, 0);
            }
            pending = new_pending;
        }
        if total_read == 0 {
            anyhow::bail!("media {} is empty", path.display());
        }
        if pending > 0 {
            base64_encode_into(&read_buf[..pending], &mut json_buf);
        }
        drop(read_buf);
        drop(file);
        json_buf.extend_from_slice(br#""}"#);

        let body = Bytes::from(json_buf);
        self.upload_media_json_bytes(target, file_type, body).await
    }

    /// Sends a previously uploaded `file_info` token as a rich-media reply (`msg_type=7`).
    pub(crate) async fn send_uploaded_media_with_meta(
        &self,
        target: QqTarget<'_>,
        file_info: &str,
        msg_id: &str,
        file_type: QqMediaFileType,
    ) -> Result<MessageResponse> {
        match self
            .post_message_with_proactive_retry(target, OutgoingPayload::Media(file_info), msg_id)
            .await?
        {
            PostOutcome::Sent(meta) => Ok(meta),
            PostOutcome::Rejected { status, body, .. } => anyhow::bail!(
                "QQ {} message failed: HTTP {status} - {body}",
                file_type.label()
            ),
        }
    }

    /// Uploads a local media/document file (`file_data` base64, up to 5 MB) and returns full
    /// [`MessageResponse`] metadata (`id` + `ext_info.ref_idx`).
    pub(crate) async fn send_media_file_with_meta(
        &self,
        target: QqTarget<'_>,
        path: &Path,
        msg_id: &str,
        file_type: QqMediaFileType,
    ) -> Result<MessageResponse> {
        let file_info = self.upload_media_file(target, path, file_type).await?;
        self.send_uploaded_media_with_meta(target, &file_info, msg_id, file_type)
            .await
    }

    /// Uploads a local media/document file (`file_data` base64, up to 5 MB) and sends it as a
    /// rich-media reply (`msg_type=7`) to either C2C or Group.
    #[cfg(test)]
    pub(crate) async fn send_media_file(
        &self,
        target: QqTarget<'_>,
        path: &Path,
        msg_id: &str,
        file_type: QqMediaFileType,
    ) -> Result<Option<String>> {
        self.send_media_file_with_meta(target, path, msg_id, file_type)
            .await
            .map(|m| m.id)
    }

    async fn upload_media_json_bytes(
        &self,
        target: QqTarget<'_>,
        file_type: QqMediaFileType,
        body: Bytes,
    ) -> Result<String> {
        let files_url = target.files_url(&self.api_base_url);

        for attempt in 0..=API_MAX_RETRIES {
            let res = self
                .execute_authorized("upload_media", |auth| {
                    self.http
                        .post(&files_url)
                        .timeout(self.media_timeout)
                        .header("Authorization", auth)
                        .header(CONTENT_TYPE, "application/json")
                        .body(body.clone())
                })
                .await;

            match res {
                Ok(resp) => {
                    if !resp.status.is_success() {
                        if attempt < API_MAX_RETRIES && is_retryable_api_status(resp.status) {
                            let backoff = resp
                                .retry_after
                                .unwrap_or_else(|| API_RETRY_BACKOFF * (attempt as u32 + 1));
                            warn!(
                                target = target.kind_label(),
                                file_type = file_type.label(),
                                status = %resp.status,
                                attempt = attempt + 1,
                                max_attempts = API_MAX_RETRIES + 1,
                                backoff_ms = backoff.as_millis(),
                                "QQ media upload returned transient HTTP status; retrying"
                            );
                            tokio::time::sleep(backoff).await;
                            continue;
                        }
                        anyhow::bail!(
                            "QQ {} upload failed: HTTP {} - {}",
                            file_type.label(),
                            resp.status,
                            resp.body
                        );
                    }

                    let parsed: UploadMediaResponse = serde_json::from_str(&resp.body)
                        .with_context(|| {
                            format!(
                                "Failed to parse QQ {} upload response JSON ({} bytes, keys: [{}])",
                                file_type.label(),
                                resp.body.len(),
                                json_keys_preview(&resp.body)
                            )
                        })?;
                    debug!(
                        file_type = file_type.as_u8(),
                        file_uuid = parsed.file_uuid.as_deref().unwrap_or(""),
                        ttl = parsed.ttl,
                        id = parsed.id.as_deref().unwrap_or(""),
                        "QQ media upload metadata received"
                    );
                    let Some(file_info) = parsed.file_info.filter(|s| !s.is_empty()) else {
                        anyhow::bail!(
                            "QQ {} upload returned no file_info: {}",
                            file_type.label(),
                            resp.body
                        );
                    };
                    return Ok(file_info);
                }
                Err(AuthorizedRequestError::Transport(err)) => {
                    if attempt < API_MAX_RETRIES && is_retryable_download_error(&err) {
                        let backoff = API_RETRY_BACKOFF * (attempt as u32 + 1);
                        warn!(
                            target = target.kind_label(),
                            file_type = file_type.label(),
                            attempt = attempt + 1,
                            max_attempts = API_MAX_RETRIES + 1,
                            backoff_ms = backoff.as_millis(),
                            error = %err,
                            "QQ media upload hit transient transport error; retrying"
                        );
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    return Err(err)
                        .with_context(|| format!("Failed to upload QQ {}", file_type.label()));
                }
                Err(AuthorizedRequestError::Token(err)) => {
                    return Err(err)
                        .with_context(|| format!("Failed to upload QQ {}", file_type.label()));
                }
            }
        }

        anyhow::bail!("Failed to upload QQ {} after retries", file_type.label())
    }

    async fn upload_media_json_and_send(
        &self,
        target: QqTarget<'_>,
        msg_id: &str,
        file_type: QqMediaFileType,
        body: Bytes,
    ) -> Result<MessageResponse> {
        let file_info = self
            .upload_media_json_bytes(target, file_type, body)
            .await?;
        self.send_uploaded_media_with_meta(target, &file_info, msg_id, file_type)
            .await
    }

    /// Uploads owned in-memory media bytes (`file_data` base64), dropping the raw bytes
    /// immediately before network I/O to minimize peak RAM, and sends a `msg_type=7` reply.
    pub(crate) async fn send_rich_media_owned_bytes_with_meta(
        &self,
        target: QqTarget<'_>,
        bytes: Bytes,
        msg_id: &str,
        file_type: QqMediaFileType,
        file_name: &str,
    ) -> Result<MessageResponse> {
        let body = build_upload_media_json_bytes(file_type, Some(file_name), &bytes)?;
        drop(bytes);
        self.upload_media_json_and_send(target, msg_id, file_type, body)
            .await
    }

    /// Uploads in-memory media bytes (`file_data` base64) and sends a `msg_type=7` reply,
    /// returning full [`MessageResponse`] metadata (`id` + `ext_info.ref_idx`).
    #[allow(dead_code)]
    pub(crate) async fn send_rich_media_bytes_with_meta(
        &self,
        target: QqTarget<'_>,
        bytes: &[u8],
        msg_id: &str,
        file_type: QqMediaFileType,
        file_name: &str,
    ) -> Result<MessageResponse> {
        let body = build_upload_media_json_bytes(file_type, Some(file_name), bytes)?;
        self.upload_media_json_and_send(target, msg_id, file_type, body)
            .await
    }

    /// Uploads in-memory media bytes (`file_data` base64) and sends a `msg_type=7` reply without
    /// touching local disk.
    #[cfg(test)]
    pub(crate) async fn send_rich_media_bytes(
        &self,
        target: QqTarget<'_>,
        bytes: &[u8],
        msg_id: &str,
        file_type: QqMediaFileType,
        file_name: &str,
    ) -> Result<Option<String>> {
        self.send_rich_media_bytes_with_meta(target, bytes, msg_id, file_type, file_name)
            .await
            .map(|m| m.id)
    }

    /// Uploads media from a public HTTP/HTTPS `url` (`srv_send_msg: false`) and sends `msg_type=7`.
    #[cfg(test)]
    pub(crate) async fn send_rich_media_url(
        &self,
        target: QqTarget<'_>,
        media_url: &str,
        msg_id: &str,
        file_type: QqMediaFileType,
        file_name: Option<&str>,
    ) -> Result<Option<String>> {
        if !(media_url.starts_with("https://") || media_url.starts_with("http://")) {
            anyhow::bail!(
                "QQ {} URL must start with http:// or https://",
                file_type.label()
            );
        }

        let upload_req = UploadMediaRequest {
            file_type: file_type.as_u8(),
            srv_send_msg: false,
            file_name,
            file_data: None,
            url: Some(media_url),
        };
        let body =
            Bytes::from(serde_json::to_vec(&upload_req).with_context(|| {
                format!("Failed to serialize QQ {} URL upload", file_type.label())
            })?);

        self.upload_media_json_and_send(target, msg_id, file_type, body)
            .await
            .map(|m| m.id)
    }

    /// Recalls/deletes an existing C2C or Group message.
    pub(crate) async fn delete_message(
        &self,
        target: QqTarget<'_>,
        message_id: &str,
    ) -> Result<()> {
        let url = target.delete_message_url(&self.api_base_url, message_id);
        let resp = self
            .execute_authorized("delete_message", |auth| {
                self.http
                    .delete(&url)
                    .timeout(self.json_timeout)
                    .header("Authorization", auth)
            })
            .await
            .map_err(AuthorizedRequestError::into_anyhow)
            .with_context(|| format!("Failed to recall {} message", target.kind_label()))?;

        if !resp.status.is_success() {
            let is_expired_recall =
                parse_qq_api_error(&resp.body).is_some_and(|e| e.error_code() == Some(40_064_004));
            if is_expired_recall {
                debug!(
                    target = target.kind_label(),
                    "QQ placeholder message exceeded 2-minute recall TTL (40064004); ignoring"
                );
            } else {
                warn!(
                    target = target.kind_label(),
                    status = %resp.status,
                    error_body = %resp.body,
                    "QQ delete_message returned non-success"
                );
            }
            anyhow::bail!(
                "QQ delete_message ({}) failed: HTTP {} - {}",
                target.kind_label(),
                resp.status,
                resp.body
            );
        }
        Ok(())
    }
}

struct AuthorizedResponse {
    status: reqwest::StatusCode,
    body: String,
    retry_after: Option<Duration>,
}

enum AuthorizedRequestError {
    Token(anyhow::Error),
    Transport(reqwest::Error),
}

impl AuthorizedRequestError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Token(err) => err,
            Self::Transport(err) => err.into(),
        }
    }
}

#[derive(Clone, Copy)]
enum OutgoingPayload<'a> {
    Text(&'a str),
    Markdown(&'a str),
    Media(&'a str),
}

enum PostOutcome {
    Sent(MessageResponse),
    Rejected {
        status: reqwest::StatusCode,
        body: String,
        passive_exhausted: bool,
    },
}

enum DownloadStreamError {
    Network(reqwest::Error),
    Fatal(anyhow::Error),
}

#[inline]
fn is_retryable_download_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect() || err.is_request() || err.is_body()
}

#[inline]
fn is_retryable_download_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

#[inline]
fn is_retryable_api_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

#[inline]
fn is_retryable_post_error(err: &reqwest::Error, is_passive: bool) -> bool {
    if is_passive {
        is_retryable_download_error(err)
    } else {
        err.is_connect()
    }
}

fn parse_retry_after_header(resp: &reqwest::Response) -> Option<Duration> {
    let raw = resp.headers().get(RETRY_AFTER)?.to_str().ok()?.trim();
    let secs = raw.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs).clamp(API_RETRY_BACKOFF, API_MAX_RETRY_AFTER))
}

/// Classifies an HTTP 401 response body, returning `(should_invalidate_and_retry, qq_error_code)`.
///
/// Only genuine token expiration / invalid-token errors trigger cached token invalidation and a
/// single immediate retry. Non-token 401 rejections such as `11298` (source IP not in whitelist)
/// and `100017` (rate limit) MUST NOT invalidate the cached token or storm the API.
#[must_use]
fn classify_401_token_error(body: &str) -> (bool, Option<i64>) {
    let parsed = parse_qq_api_error(body);
    let code = parsed.as_ref().and_then(QqApiErrorResponse::error_code);

    if let Some(c) = code {
        if matches!(c, 11_298 | 100_017 | 11_292 | 40_034_105 | 40_034_128) {
            return (false, Some(c));
        }
        if matches!(
            c,
            11_242 | 11_243 | 11_244 | 11_250 | 11_253 | 11_254 | 11_255 | 11_264
        ) {
            return (true, Some(c));
        }
    }

    let raw_msg = parsed
        .as_ref()
        .and_then(|e| e.message.as_deref())
        .unwrap_or(body);
    let lower = raw_msg.to_ascii_lowercase();
    if lower.contains("whitelist")
        || lower.contains("source ip")
        || lower.contains("client ip")
        || lower.contains("ip not")
        || lower.contains("rate limit")
        || lower.contains("too many")
        || lower.contains("freq")
        || lower.contains("no permission")
        || lower.contains("forbidden")
        || raw_msg.contains("白名单")
        || raw_msg.contains("源IP")
        || raw_msg.contains("源ip")
        || raw_msg.contains("频率")
        || raw_msg.contains("限流")
        || raw_msg.contains("无权限")
    {
        return (false, code);
    }

    let mentions_token_or_expiry = lower.contains("token")
        || lower.contains("expire")
        || lower.contains("unauth")
        || lower.contains("credential")
        || raw_msg.contains("过期")
        || raw_msg.contains("失效")
        || raw_msg.contains("鉴权")
        || raw_msg.contains("认证")
        || raw_msg.contains("签名");

    if code.is_some() {
        return (mentions_token_or_expiry, code);
    }

    if body.trim().is_empty() || mentions_token_or_expiry || lower.contains("invalid") {
        (true, None)
    } else {
        (false, None)
    }
}

fn write_upload_json_prefix(
    buf: &mut Vec<u8>,
    file_type: QqMediaFileType,
    file_name: Option<&str>,
) -> Result<()> {
    write!(
        buf,
        r#"{{"file_type":{},"srv_send_msg":false"#,
        file_type.as_u8()
    )?;
    if let Some(name) = file_name {
        buf.extend_from_slice(br#","file_name":"#);
        serde_json::to_writer(&mut *buf, name)
            .context("Failed to JSON-encode QQ media file_name")?;
    }
    buf.extend_from_slice(br#","file_data":""#);
    Ok(())
}

fn build_upload_media_json_bytes(
    file_type: QqMediaFileType,
    file_name: Option<&str>,
    bytes: &[u8],
) -> Result<Bytes> {
    if bytes.is_empty() {
        anyhow::bail!("QQ {} upload payload is empty", file_type.label());
    }
    if bytes.len() as u64 > MAX_DIRECT_MEDIA_BYTES {
        anyhow::bail!(
            "QQ {} is {} bytes; direct upload allows {MAX_DIRECT_MEDIA_BYTES}",
            file_type.label(),
            bytes.len()
        );
    }

    let encoded_len = bytes.len().div_ceil(3).saturating_mul(4);
    let name_extra = file_name.map_or(0, str::len);
    let mut json_buf = Vec::with_capacity(encoded_len + name_extra + 96);
    write_upload_json_prefix(&mut json_buf, file_type, file_name)?;
    base64_encode_into(bytes, &mut json_buf);
    json_buf.extend_from_slice(br#""}"#);
    Ok(Bytes::from(json_buf))
}

/// Returns `true` when the QQ API body reports code `40034105` (no proactive message permission).
#[inline]
#[must_use]
pub(crate) fn is_proactive_permission_error(body: &str) -> bool {
    parse_qq_api_error(body).is_some_and(|e| e.error_code() == Some(40_034_105))
}

/// Returns `true` when a delivery error indicates passive reply exhaustion (`40034128`) or
/// missing proactive messaging permission (`40034105`).
#[must_use]
pub(crate) fn is_passive_or_proactive_limit_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    msg.contains("40034128") || msg.contains("40034105")
}

/// Returns `true` when the QQ API body reports a URL-not-allowed rejection (`40034101`,
/// `40034102`, `40034103`, `22009`, or an explicit URL-restriction error message).
#[must_use]
pub(crate) fn is_url_not_allowed_error(body: &str) -> bool {
    let parsed = parse_qq_api_error(body);
    if let Some(code) = parsed.as_ref().and_then(QqApiErrorResponse::error_code) {
        if matches!(code, 40_034_101 | 40_034_102 | 40_034_103 | 22_009) {
            return true;
        }
        if matches!(code, 40_034_128 | 40_034_105 | 11_298 | 100_017) {
            return false;
        }
    }

    let raw_msg = parsed
        .as_ref()
        .and_then(|e| e.message.as_deref())
        .unwrap_or(body);
    let lower = raw_msg.to_ascii_lowercase();
    let mentions_url =
        lower.contains("url") || raw_msg.contains("外链") || raw_msg.contains("链接");
    if !mentions_url {
        return false;
    }

    lower.contains("not allow")
        || lower.contains("forbid")
        || lower.contains("disallow")
        || lower.contains("whitelist")
        || lower.contains("ban")
        || lower.contains("block")
        || lower.contains("reject")
        || lower.contains("invalid")
        || lower.contains("limit")
        || raw_msg.contains("不允许")
        || raw_msg.contains("禁止")
        || raw_msg.contains("不支持")
        || raw_msg.contains("非法")
        || raw_msg.contains("外链")
}

/// Returns `true` when the QQ API body reports code `40034006` (`消息内容违规`) or an explicit
/// content-filter / moderation rejection.
#[must_use]
pub(crate) fn is_content_violation_error(body: &str) -> bool {
    let parsed = parse_qq_api_error(body);
    if let Some(code) = parsed.as_ref().and_then(QqApiErrorResponse::error_code)
        && code == 40_034_006
    {
        return true;
    }
    let raw_msg = parsed
        .as_ref()
        .and_then(|e| e.message.as_deref())
        .unwrap_or(body);
    raw_msg.contains("内容违规")
        || raw_msg.contains("消息内容违规")
        || raw_msg.contains("敏感词")
}

/// Returns `true` when a delivery error wraps a QQ content-filter rejection (`40034006`).
#[must_use]
pub(crate) fn is_content_violation_anyhow(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    msg.contains("40034006") || msg.contains("内容违规") || msg.contains("敏感词")
}

/// Returns `true` ONLY for explicit client-side "Markdown unsupported / no Markdown permission"
/// rejections, never for transient server errors, rate limits (`429`), passive reply exhaustion
/// (`40034128`), proactive permission failures (`40034105`), URL blocks, or content-filter blocks.
#[must_use]
fn is_markdown_unsupported_rejection(status: reqwest::StatusCode, body: &str) -> bool {
    if !status.is_client_error()
        || status == reqwest::StatusCode::UNAUTHORIZED
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || is_url_not_allowed_error(body)
        || is_content_violation_error(body)
    {
        return false;
    }
    let parsed = parse_qq_api_error(body);
    if let Some(code) = parsed.as_ref().and_then(|e| e.error_code()) {
        if matches!(
            code,
            40_034_128 | 40_034_105 | 40_034_101 | 40_034_102 | 40_034_103 | 22_009
        ) {
            return false;
        }
        if matches!(code, 40_034_025 | 40_054_005 | 50_056 | 11_292) {
            return true;
        }
    }

    let raw_msg = parsed
        .as_ref()
        .and_then(|e| e.message.as_deref())
        .unwrap_or(body);
    let lower = raw_msg.to_ascii_lowercase();
    if lower.contains("proactive")
        || lower.contains("passive")
        || lower.contains("rate limit")
        || lower.contains("too many")
        || lower.contains("freq")
        || raw_msg.contains("主动")
        || raw_msg.contains("被动")
    {
        return false;
    }

    lower.contains("markdown")
        || lower.contains("msg_type")
        || lower.contains("template")
        || lower.contains("not support")
        || lower.contains("unsupported")
        || lower.contains("no permission")
        || raw_msg.contains("不支持")
        || raw_msg.contains("无权限")
}

/// Computes token cache validity duration with a clamped early-refresh margin so short-TTL
/// tokens (`<= 300s`) still stay cached for half their lifetime instead of expiring immediately.
#[inline]
#[must_use]
pub(crate) fn compute_token_valid_duration(expires_in_secs: u64) -> Duration {
    let margin = TOKEN_REFRESH_MARGIN_SECS.min(expires_in_secs / 2);
    Duration::from_secs(expires_in_secs.saturating_sub(margin))
}

fn msg_seq_counter() -> &'static AtomicU64 {
    MSG_SEQ_COUNTER.get_or_init(|| {
        let seed = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| {
            let secs = d.as_secs();
            let millis = u64::from(d.subsec_millis());
            let pid = u64::from(std::process::id());
            (secs.wrapping_mul(131) ^ millis ^ pid.wrapping_mul(17)) % 65_535
        });
        AtomicU64::new(seed)
    })
}

/// Generates a monotonically advancing `msg_seq` in `1..=65535`, initialized from wall-clock low
/// bits at startup to avoid collisions across rapid restarts within QQ's 5-minute dedup window.
#[inline]
#[must_use]
pub(crate) fn next_msg_seq() -> u32 {
    ((msg_seq_counter().fetch_add(1, Ordering::Relaxed) % 65_535) + 1) as u32
}

async fn read_response_text(resp: reqwest::Response, context_label: &str) -> String {
    match resp.text().await {
        Ok(text) => text,
        Err(err) => {
            warn!(
                context = context_label,
                error = %err,
                "Failed to read QQ API response body"
            );
            String::new()
        }
    }
}

fn parse_message_response(body: &str, context_label: &str) -> MessageResponse {
    if body.trim().is_empty() {
        return MessageResponse::default();
    }
    match serde_json::from_str::<MessageResponse>(body) {
        Ok(parsed) => {
            if parsed.id.is_some() && parsed.ref_idx().is_none() {
                let now_secs = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let prev = MISSING_REF_IDX_WARN_SECS.load(Ordering::Relaxed);
                if now_secs.saturating_sub(prev) >= 600
                    && MISSING_REF_IDX_WARN_SECS
                        .compare_exchange(prev, now_secs, Ordering::AcqRel, Ordering::Relaxed)
                        .is_ok()
                {
                    warn!(
                        context = context_label,
                        msg_id = parsed.id.as_deref().unwrap_or(""),
                        keys = %json_keys_preview(body),
                        "QQ MessageResponse returned id without ext_info.ref_idx; quote-replies will rely on content-match fallback"
                    );
                }
            }
            parsed
        }
        Err(err) => {
            warn!(
                context = context_label,
                error = %err,
                body_len = body.len(),
                "Failed to parse QQ MessageResponse JSON"
            );
            MessageResponse::default()
        }
    }
}

/// Keys present in a JSON body, used for parse-error context. The raw body is never logged:
/// a failed `getAppAccessToken` parse used to write a live bearer token into journald.
fn json_keys_preview(text: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Object(map)) => map.keys().cloned().collect::<Vec<_>>().join(","),
        _ => String::new(),
    }
}

/// Appends standard-alphabet RFC 4648 base64 directly into `out`.
fn base64_encode_into(bytes: &[u8], out: &mut Vec<u8>) {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (chunks, remainder) = bytes.as_chunks::<3>();

    for &[b0, b1, b2] in chunks {
        let packed = (usize::from(b0) << 16) | (usize::from(b1) << 8) | usize::from(b2);
        out.extend_from_slice(&[
            ALPHABET[(packed >> 18) & 63],
            ALPHABET[(packed >> 12) & 63],
            ALPHABET[(packed >> 6) & 63],
            ALPHABET[packed & 63],
        ]);
    }

    match remainder {
        [b0] => {
            let packed = usize::from(*b0) << 16;
            out.extend_from_slice(&[
                ALPHABET[(packed >> 18) & 63],
                ALPHABET[(packed >> 12) & 63],
                b'=',
                b'=',
            ]);
        }
        [b0, b1] => {
            let packed = (usize::from(*b0) << 16) | (usize::from(*b1) << 8);
            out.extend_from_slice(&[
                ALPHABET[(packed >> 18) & 63],
                ALPHABET[(packed >> 12) & 63],
                ALPHABET[(packed >> 6) & 63],
                b'=',
            ]);
        }
        _ => {}
    }
}

/// Standard-alphabet base64 for QQ's `file_data` field without per-char UTF-8 push overhead.
#[allow(dead_code)]
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len().div_ceil(3) * 4);
    base64_encode_into(bytes, &mut out);
    String::from_utf8(out).expect("base64 alphabet is pure ASCII")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_http<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(String, String) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(4096);
                    let mut tmp = [0u8; 2048];
                    let header_end;
                    loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }

                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);

                    while buf.len() < header_end + content_len {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }

                    let req_line = headers.lines().next().unwrap_or("").to_string();
                    let body = String::from_utf8_lossy(
                        &buf[header_end..(header_end + content_len).min(buf.len())],
                    )
                    .to_string();

                    let (status, resp_body) = handler(req_line, body);
                    let reason = match status {
                        200 => "OK",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let raw_resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(raw_resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        (format!("http://{addr}"), handle)
    }

    #[test]
    fn json_keys_preview_never_echoes_values() {
        let preview = json_keys_preview(r#"{"access_token":"secret-value","expires_in":"4875"}"#);
        assert!(preview.contains("access_token"));
        assert!(preview.contains("expires_in"));
        assert!(!preview.contains("secret-value"));
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn compute_token_valid_duration_clamps_short_ttls() {
        assert_eq!(
            compute_token_valid_duration(7200),
            Duration::from_secs(6900)
        );
        assert_eq!(compute_token_valid_duration(300), Duration::from_secs(150));
        assert_eq!(compute_token_valid_duration(60), Duration::from_secs(30));
        assert_eq!(compute_token_valid_duration(1), Duration::from_secs(1));
        assert_eq!(compute_token_valid_duration(0), Duration::from_secs(0));
    }

    #[test]
    fn next_msg_seq_advances_without_collision_and_stays_within_u16() {
        let first = next_msg_seq();
        let second = next_msg_seq();
        let third = next_msg_seq();
        assert_ne!(first, second);
        assert_ne!(second, third);
        assert!(first <= 0xFFFF && second <= 0xFFFF && third <= 0xFFFF);
    }

    #[test]
    fn qq_target_builds_c2c_and_group_urls_and_redacts_debug() {
        let c2c = QqTarget::C2c("u123");
        let grp = QqTarget::Group("g456");
        assert_eq!(
            c2c.messages_url("https://api.example"),
            "https://api.example/v2/users/u123/messages"
        );
        assert_eq!(
            grp.messages_url("https://api.example"),
            "https://api.example/v2/groups/g456/messages"
        );
        assert_eq!(
            c2c.files_url("https://api.example"),
            "https://api.example/v2/users/u123/files"
        );
        assert_eq!(
            grp.files_url("https://api.example"),
            "https://api.example/v2/groups/g456/files"
        );
        assert_eq!(
            c2c.delete_message_url("https://api.example", "m1"),
            "https://api.example/v2/users/u123/messages/m1"
        );

        let client = QqClient::new_for_test(
            "app1",
            "super-secret-value",
            "http://127.0.0.1:1",
            "http://127.0.0.1:2",
        );
        let dbg = format!("{client:?}");
        assert!(dbg.contains("app1"));
        assert!(!dbg.contains("super-secret-value"));
    }

    #[tokio::test]
    async fn client_singleflight_caches_token_and_retries_once_on_401() {
        let token_calls = Arc::new(AtomicUsize::new(0));
        let api_calls = Arc::new(AtomicUsize::new(0));

        let tc = token_calls.clone();
        let ac = api_calls.clone();
        let (base_url, server) = spawn_mock_http(move |req_line, _body| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                let n = tc.fetch_add(1, Ordering::SeqCst) + 1;
                (
                    200,
                    format!(r#"{{"access_token":"tok_{n}","expires_in":7200}}"#),
                )
            } else if req_line.starts_with("GET /gateway/bot ") {
                let n = ac.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    (401, r#"{"message":"expired"}"#.to_string())
                } else {
                    (200, r#"{"url":"wss://gateway.example"}"#.to_string())
                }
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let client = Arc::new(QqClient::new_for_test("id", "sec", &base_url, &base_url));

        // Concurrent get_auth_header calls coalesce into a single token POST.
        let (h1, h2, h3) = tokio::join!(
            client.get_auth_header(),
            client.get_auth_header(),
            client.get_auth_header()
        );
        assert_eq!(h1.unwrap(), "QQBot tok_1");
        assert_eq!(h2.unwrap(), "QQBot tok_1");
        assert_eq!(h3.unwrap(), "QQBot tok_1");
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);

        // First /gateway/bot gets 401 -> invalidates tok_1 -> refreshes to tok_2 -> succeeds.
        let gw = client.get_gateway_url().await.unwrap();
        assert_eq!(gw, "wss://gateway.example");
        assert_eq!(token_calls.load(Ordering::SeqCst), 2);
        assert_eq!(api_calls.load(Ordering::SeqCst), 2);
        assert_eq!(client.get_auth_header().await.unwrap(), "QQBot tok_2");

        server.abort();
    }

    #[tokio::test]
    async fn send_message_falls_back_on_http_rejection_but_propagates_transport_errors() {
        let sent_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sb = sent_bodies.clone();
        let (base_url, server) = spawn_mock_http(move |req_line, body| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                (
                    200,
                    r#"{"access_token":"tok","expires_in":7200}"#.to_string(),
                )
            } else if req_line.starts_with("POST /v2/users/u1/messages ") {
                sb.lock().unwrap().push(body.clone());
                if body.contains(r#""msg_type":2"#) {
                    (400, r#"{"message":"markdown disabled"}"#.to_string())
                } else {
                    (200, r#"{"id":"sent_plain_1"}"#.to_string())
                }
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        let msg_id = client
            .send_message(QqTarget::C2c("u1"), "### 标题\n> • **Key**: Val", "m_1")
            .await
            .unwrap();
        assert_eq!(msg_id.as_deref(), Some("sent_plain_1"));

        {
            let bodies = sent_bodies.lock().unwrap();
            assert_eq!(bodies.len(), 2);
            assert!(bodies[0].contains(r#""msg_type":2"#));
            assert!(bodies[1].contains(r#""msg_type":0"#));
            assert!(bodies[1].contains("📌 【标题】"));
            assert!(!bodies[1].contains("**Key**"));
        }

        // Transport error: close port and ensure send_message returns Err instead of swallowing it.
        server.abort();
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);
        let dead_client = QqClient::new_for_test(
            "id",
            "sec",
            format!("http://{dead_addr}"),
            format!("http://{dead_addr}"),
        );
        // Seed token cache so only send_message hits the closed port.
        dead_client.store_cached_token(CachedToken {
            token: "t".into(),
            auth_header: "QQBot t".into(),
            expires_at: Instant::now() + Duration::from_secs(60),
        });
        assert!(
            dead_client
                .send_message(QqTarget::C2c("u1"), "hello", "m_2")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn download_attachment_streams_and_cleans_up_when_over_limit() {
        let (base_url, server) = spawn_mock_http(|req_line, _| {
            if req_line.starts_with("GET /big ") {
                (200, "0123456789abcdef".to_string())
            } else if req_line.starts_with("GET /ok ") {
                (200, "hello!".to_string())
            } else {
                (404, String::new())
            }
        })
        .await;

        let dir = std::env::temp_dir().join(format!("agygram_qq_dl_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);

        let ok_path = dir.join("ok.bin");
        let n = client
            .download_attachment(&format!("{base_url}/ok"), &ok_path, 16)
            .await
            .unwrap();
        assert_eq!(n, 6);
        assert_eq!(std::fs::read(&ok_path).unwrap(), b"hello!");

        let big_path = dir.join("big.bin");
        let err = client
            .download_attachment(&format!("{base_url}/big"), &big_path, 8)
            .await
            .expect_err("oversized file must fail");
        assert!(err.to_string().contains("limit"));
        assert!(!big_path.exists(), "partial file must be removed on error");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rich_media_bytes_and_delete_message_errors() {
        let upload_payloads = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let up = upload_payloads.clone();
        let (base_url, server) = spawn_mock_http(move |req_line, body| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                (
                    200,
                    r#"{"access_token":"tok","expires_in":7200}"#.to_string(),
                )
            } else if req_line.starts_with("POST /v2/groups/g1/files ") {
                up.lock().unwrap().push(body);
                (200, r#"{"file_info":"fi_abc"}"#.to_string())
            } else if req_line.starts_with("POST /v2/groups/g1/messages ") {
                up.lock().unwrap().push(body);
                (200, r#"{"id":"voice_msg_1"}"#.to_string())
            } else if req_line.starts_with("DELETE /v2/groups/g1/messages/bad ") {
                (404, r#"{"message":"not found"}"#.to_string())
            } else {
                (200, "{}".to_string())
            }
        })
        .await;

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        let id = client
            .send_rich_media_bytes(
                QqTarget::Group("g1"),
                b"fake-mp3-bytes",
                "m99",
                QqMediaFileType::Voice,
                "voice.mp3",
            )
            .await
            .unwrap();
        assert_eq!(id.as_deref(), Some("voice_msg_1"));

        {
            let calls = upload_payloads.lock().unwrap();
            assert_eq!(calls.len(), 2);
            assert!(calls[0].contains(r#""file_type":3"#));
            assert!(calls[0].contains(&base64_encode(b"fake-mp3-bytes")));
            assert!(calls[1].contains(r#""msg_type":7"#));
            assert!(calls[1].contains(r#""file_info":"fi_abc""#));
        }

        assert!(
            client
                .delete_message(QqTarget::Group("g1"), "bad")
                .await
                .is_err()
        );

        server.abort();
    }

    #[tokio::test]
    async fn send_message_retries_proactively_on_40034128_passive_limit() {
        let sent_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sb = sent_bodies.clone();
        let (base_url, server) = spawn_mock_http(move |req_line, body| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                (
                    200,
                    r#"{"access_token":"tok","expires_in":7200}"#.to_string(),
                )
            } else if req_line.starts_with("POST /v2/groups/g1/messages ") {
                sb.lock().unwrap().push(body.clone());
                if body.contains("msg_id") {
                    (
                        400,
                        r#"{"code":40034128,"message":"passive limit reached"}"#.to_string(),
                    )
                } else {
                    (200, r#"{"id":"proactive_msg_1"}"#.to_string())
                }
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        let msg_id = client
            .send_message(QqTarget::Group("g1"), "hello", "m_expired")
            .await
            .unwrap();
        assert_eq!(msg_id.as_deref(), Some("proactive_msg_1"));

        let bodies = sent_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].contains(r#""msg_id":"m_expired""#));
        assert!(bodies[0].contains(r#""msg_seq":"#));
        assert!(!bodies[1].contains("msg_id"));
        assert!(!bodies[1].contains("msg_seq"));

        server.abort();
    }

    #[tokio::test]
    async fn send_media_file_and_url_support_video_and_file_types() {
        let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let reqs = requests.clone();
        let (base_url, server) = spawn_mock_http(move |req_line, body| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                (
                    200,
                    r#"{"access_token":"tok","expires_in":7200}"#.to_string(),
                )
            } else if req_line.starts_with("POST /v2/groups/g1/files ") {
                reqs.lock().unwrap().push(body);
                (200, r#"{"file_info":"fi_file_1"}"#.to_string())
            } else if req_line.starts_with("POST /v2/groups/g1/messages ") {
                reqs.lock().unwrap().push(body);
                (200, r#"{"id":"media_msg_1"}"#.to_string())
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let dir =
            std::env::temp_dir().join(format!("agygram_qq_media_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pdf_path = dir.join("report.pdf");
        std::fs::write(&pdf_path, b"%PDF-1.4\nhello").unwrap();
        let mp4_path = dir.join("clip.mp4");
        std::fs::write(&mp4_path, b"mp4-bytes").unwrap();

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        assert_eq!(
            client
                .send_media_file(
                    QqTarget::Group("g1"),
                    &pdf_path,
                    "m_1",
                    QqMediaFileType::File
                )
                .await
                .unwrap()
                .as_deref(),
            Some("media_msg_1")
        );
        assert_eq!(
            client
                .send_media_file(
                    QqTarget::Group("g1"),
                    &mp4_path,
                    "m_2",
                    QqMediaFileType::Video
                )
                .await
                .unwrap()
                .as_deref(),
            Some("media_msg_1")
        );
        assert_eq!(
            client
                .send_rich_media_url(
                    QqTarget::Group("g1"),
                    "https://example.com/archive.zip",
                    "m_3",
                    QqMediaFileType::File,
                    Some("archive.zip"),
                )
                .await
                .unwrap()
                .as_deref(),
            Some("media_msg_1")
        );

        let calls = requests.lock().unwrap();
        assert_eq!(calls.len(), 6);
        assert!(calls[0].contains(r#""file_type":4"#));
        assert!(calls[0].contains(r#""file_name":"report.pdf""#));
        assert!(calls[2].contains(r#""file_type":2"#));
        assert!(calls[2].contains(r#""file_name":"clip.mp4""#));
        assert!(calls[4].contains(r#""file_type":4"#));
        assert!(calls[4].contains(r#""url":"https://example.com/archive.zip""#));

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn empty_access_token_is_rejected_and_not_cached() {
        let (base_url, server) = spawn_mock_http(|req_line, _| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                (
                    200,
                    r#"{"access_token":"  ","expires_in":7200}"#.to_string(),
                )
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        let err = client
            .get_auth_header()
            .await
            .expect_err("empty token must be rejected");
        assert!(err.to_string().contains("empty access_token"));
        assert!(client.read_cached_token().is_none());

        server.abort();
    }

    #[tokio::test]
    async fn markdown_rejection_caches_plain_fast_path_and_plain_method_skips_probe() {
        let sent_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sb = sent_bodies.clone();
        let (base_url, server) = spawn_mock_http(move |req_line, body| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                (
                    200,
                    r#"{"access_token":"tok","expires_in":7200}"#.to_string(),
                )
            } else if req_line.starts_with("POST /v2/users/u1/messages ") {
                sb.lock().unwrap().push(body.clone());
                if body.contains(r#""msg_type":2"#) {
                    (
                        403,
                        r#"{"code":40034025,"message":"no markdown permission"}"#.to_string(),
                    )
                } else {
                    (200, r#"{"id":"sent_ok"}"#.to_string())
                }
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);

        // Plain-text helper always sends msg_type=0 in a single RTT without probing Markdown.
        assert_eq!(
            client
                .send_plain_message(QqTarget::C2c("u1"), "我想想...", "m_0")
                .await
                .unwrap()
                .as_deref(),
            Some("sent_ok")
        );
        assert_eq!(sent_bodies.lock().unwrap().len(), 1);
        assert!(sent_bodies.lock().unwrap()[0].contains(r#""msg_type":0"#));

        // First formatted message probes Markdown (403) and falls back to plain text (200),
        // caching the plain-text fast path.
        client
            .send_message(QqTarget::C2c("u1"), "**first**", "m_1")
            .await
            .unwrap();
        assert_eq!(sent_bodies.lock().unwrap().len(), 3);

        // Second formatted message must go straight to plain text (only 1 HTTP request).
        client
            .send_message(QqTarget::C2c("u1"), "**second**", "m_2")
            .await
            .unwrap();
        let bodies = sent_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 4);
        assert!(bodies[3].contains(r#""msg_type":0"#));
        assert!(!bodies[3].contains(r#""msg_type":2"#));

        server.abort();
    }

    #[tokio::test]
    async fn passive_40034128_and_proactive_40034105_never_reprobes_msg_id_or_blacklists_markdown()
    {
        let sent_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sb = sent_bodies.clone();
        let (base_url, server) = spawn_mock_http(move |req_line, body| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                (
                    200,
                    r#"{"access_token":"tok","expires_in":7200}"#.to_string(),
                )
            } else if req_line.starts_with("POST /v2/groups/g1/messages ") {
                sb.lock().unwrap().push(body.clone());
                if body.contains("msg_id") {
                    (
                        400,
                        r#"{"code":40034128,"message":"passive reply limit reached"}"#.to_string(),
                    )
                } else {
                    (
                        400,
                        r#"{"code":40034105,"message":"no proactive message permission"}"#
                            .to_string(),
                    )
                }
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        let err = client
            .send_message_with_meta(QqTarget::Group("g1"), "**long tail**", "m_exhausted")
            .await
            .expect_err("exhausted passive + denied proactive must error");
        assert!(is_passive_or_proactive_limit_error(&err));

        // Must make exactly 2 HTTP calls (1 passive Markdown -> 40034128, 1 proactive Markdown -> 40034105),
        // NEVER re-hitting `m_exhausted` with a duplicate plain-text probe.
        let bodies = sent_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2, "must not duplicate-probe exhausted msg_id");
        assert!(bodies[0].contains(r#""msg_id":"m_exhausted""#));
        assert!(!bodies[1].contains("msg_id"));
        assert!(
            !client.is_markdown_disabled(),
            "40034128 / 40034105 must never globally blacklist Markdown"
        );

        server.abort();
    }

    #[tokio::test]
    async fn rate_limit_429_and_unrelated_errors_do_not_blacklist_markdown() {
        assert!(!is_markdown_unsupported_rejection(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"message":"too many requests"}"#
        ));
        assert!(!is_markdown_unsupported_rejection(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"code":40034128,"message":"passive limit"}"#
        ));
        assert!(!is_markdown_unsupported_rejection(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"code":40034105,"message":"no proactive permission"}"#
        ));
        assert!(!is_markdown_unsupported_rejection(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"message":"markdown service temporary error"}"#
        ));
        assert!(is_markdown_unsupported_rejection(
            reqwest::StatusCode::FORBIDDEN,
            r#"{"code":40034025,"message":"no markdown permission"}"#
        ));
        assert!(is_markdown_unsupported_rejection(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"message":"markdown disabled"}"#
        ));

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = calls.clone();
        let (base_url, server) = spawn_mock_http(move |req_line, _| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                (
                    200,
                    r#"{"access_token":"tok","expires_in":7200}"#.to_string(),
                )
            } else if req_line.starts_with("POST /v2/users/u1/messages ") {
                calls_c.fetch_add(1, Ordering::SeqCst);
                (429, r#"{"message":"rate limit exceeded"}"#.to_string())
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        assert!(
            client
                .send_message(QqTarget::C2c("u1"), "hello", "m_429")
                .await
                .is_err()
        );
        // Transient 429 retries up to `API_MAX_RETRIES` times with the same msg_seq, but never
        // falls back to plain text or blacklists Markdown.
        assert_eq!(calls.load(Ordering::SeqCst), 1 + API_MAX_RETRIES);
        assert!(!client.is_markdown_disabled());

        server.abort();
    }

    #[tokio::test]
    async fn non_token_401_11298_and_100017_do_not_invalidate_token_or_retry() {
        assert_eq!(
            classify_401_token_error(r#"{"code":11298,"message":"接口访问源IP不在白名单"}"#),
            (false, Some(11_298))
        );
        assert_eq!(
            classify_401_token_error(r#"{"code":100017,"message":"接口调用超过频率限制"}"#),
            (false, Some(100_017))
        );
        assert_eq!(
            classify_401_token_error(r#"{"code":11244,"message":"token expired"}"#),
            (true, Some(11_244))
        );
        assert_eq!(
            classify_401_token_error(r#"{"message":"expired"}"#),
            (true, None)
        );

        let token_calls = Arc::new(AtomicUsize::new(0));
        let api_calls = Arc::new(AtomicUsize::new(0));
        let tc = token_calls.clone();
        let ac = api_calls.clone();

        let (base_url, server) = spawn_mock_http(move |req_line, _| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                let n = tc.fetch_add(1, Ordering::SeqCst) + 1;
                (
                    200,
                    format!(r#"{{"access_token":"tok_{n}","expires_in":7200}}"#),
                )
            } else if req_line.starts_with("GET /gateway/bot ") {
                let n = ac.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    (
                        401,
                        r#"{"code":11298,"message":"接口访问源IP不在白名单"}"#.to_string(),
                    )
                } else {
                    (
                        401,
                        r#"{"code":100017,"message":"接口调用超过频率限制"}"#.to_string(),
                    )
                }
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        assert!(client.get_gateway_url().await.is_err());
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);
        assert_eq!(api_calls.load(Ordering::SeqCst), 1);

        assert!(client.get_gateway_url().await.is_err());
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);
        assert_eq!(api_calls.load(Ordering::SeqCst), 2);
        assert_eq!(client.get_auth_header().await.unwrap(), "QQBot tok_1");

        server.abort();
    }

    #[tokio::test]
    async fn passive_reply_retries_transient_503_and_429_preserving_same_msg_seq() {
        let seen_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sb = seen_bodies.clone();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = hits.clone();

        let (base_url, server) = spawn_mock_http(move |req_line, body| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                (
                    200,
                    r#"{"access_token":"tok","expires_in":7200}"#.to_string(),
                )
            } else if req_line.starts_with("POST /v2/groups/g1/messages ") {
                sb.lock().unwrap().push(body);
                let n = hits_c.fetch_add(1, Ordering::SeqCst) + 1;
                match n {
                    1 => (503, r#"{"message":"service unavailable"}"#.to_string()),
                    2 => (429, r#"{"message":"rate limited"}"#.to_string()),
                    _ => (200, r#"{"id":"recovered_msg_1"}"#.to_string()),
                }
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        let meta = client
            .send_plain_message_with_meta(QqTarget::Group("g1"), "hi there", "m_idemp")
            .await
            .expect("transient 503 + 429 must recover on attempt 3");
        assert_eq!(meta.id.as_deref(), Some("recovered_msg_1"));

        let bodies = seen_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 3);
        // Every retry must preserve the exact same `(msg_id, msg_seq)` payload.
        assert_eq!(bodies[0], bodies[1]);
        assert_eq!(bodies[1], bodies[2]);
        assert!(bodies[0].contains(r#""msg_id":"m_idemp""#));
        assert!(bodies[0].contains(r#""msg_seq":"#));

        server.abort();
    }

    #[tokio::test]
    async fn upload_media_file_streams_base64_across_chunks_and_retries_transient_502() {
        let upload_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let ub = upload_bodies.clone();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = hits.clone();

        let (base_url, server) = spawn_mock_http(move |req_line, body| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                (
                    200,
                    r#"{"access_token":"tok","expires_in":7200}"#.to_string(),
                )
            } else if req_line.starts_with("POST /v2/users/u1/files ") {
                ub.lock().unwrap().push(body);
                let n = hits_c.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    (502, r#"{"message":"bad gateway"}"#.to_string())
                } else {
                    (200, r#"{"file_info":"fi_streamed_1"}"#.to_string())
                }
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let dir =
            std::env::temp_dir().join(format!("agygram_qq_stream_b64_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // > 2 * MEDIA_STREAM_CHUNK_BYTES and non-multiple-of-3 to exercise carryover + padding.
        let payload: Vec<u8> = (0..100_001usize)
            .map(|i| (i.wrapping_mul(31) & 0xFF) as u8)
            .collect();
        let file_path = dir.join("streamed_chart.png");
        std::fs::write(&file_path, &payload).unwrap();

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        let file_info = client
            .upload_media_file(QqTarget::C2c("u1"), &file_path, QqMediaFileType::Image)
            .await
            .expect("streaming base64 upload must recover from transient 502");
        assert_eq!(file_info, "fi_streamed_1");

        let bodies = upload_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0], bodies[1]);
        let parsed: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(parsed["file_type"], 1);
        assert_eq!(parsed["srv_send_msg"], false);
        assert_eq!(parsed["file_name"], "streamed_chart.png");
        assert_eq!(parsed["file_data"], base64_encode(&payload));

        // Verify JSON escaping for special characters in `file_name` without OS-specific paths.
        let escaped_json = build_upload_media_json_bytes(
            QqMediaFileType::File,
            Some("chart \"quote\" \\ test.txt"),
            b"foo",
        )
        .unwrap();
        let escaped_val: serde_json::Value = serde_json::from_slice(&escaped_json).unwrap();
        assert_eq!(escaped_val["file_name"], "chart \"quote\" \\ test.txt");
        assert_eq!(escaped_val["file_data"], "Zm9v");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn download_attachment_retries_transient_5xx_but_not_404() {
        let flaky_hits = Arc::new(AtomicUsize::new(0));
        let not_found_hits = Arc::new(AtomicUsize::new(0));
        let fh = flaky_hits.clone();
        let nfh = not_found_hits.clone();

        let (base_url, server) = spawn_mock_http(move |req_line, _| {
            if req_line.starts_with("GET /flaky ") {
                let n = fh.fetch_add(1, Ordering::SeqCst) + 1;
                if n < 3 {
                    (503, "temporarily unavailable".to_string())
                } else {
                    (200, "recovered-payload".to_string())
                }
            } else if req_line.starts_with("GET /missing ") {
                nfh.fetch_add(1, Ordering::SeqCst);
                (404, "not found".to_string())
            } else {
                (404, String::new())
            }
        })
        .await;

        let dir =
            std::env::temp_dir().join(format!("agygram_qq_dl_retry_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        let ok_dest = dir.join("flaky.bin");
        let bytes = client
            .download_attachment(&format!("{base_url}/flaky"), &ok_dest, 1024)
            .await
            .expect("flaky 503 should recover within 2 retries");
        assert_eq!(bytes, 17);
        assert_eq!(flaky_hits.load(Ordering::SeqCst), 3);
        assert_eq!(std::fs::read(&ok_dest).unwrap(), b"recovered-payload");

        let miss_dest = dir.join("missing.bin");
        assert!(
            client
                .download_attachment(&format!("{base_url}/missing"), &miss_dest, 1024)
                .await
                .is_err()
        );
        assert_eq!(
            not_found_hits.load(Ordering::SeqCst),
            1,
            "404 must not be retried"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn plain_message_defangs_urls_on_url_rejection_retries_fresh_seq_and_caches() {
        assert!(is_url_not_allowed_error(
            r#"{"code":40034101,"message":"not allowed url"}"#
        ));
        assert!(is_url_not_allowed_error(
            r#"{"code":22009,"message":"不允许发送URL"}"#
        ));
        assert!(is_url_not_allowed_error(
            r#"{"message":"url is not allowed in message"}"#
        ));
        assert!(!is_url_not_allowed_error(
            r#"{"code":40034128,"message":"passive limit"}"#
        ));

        let sent_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sb = sent_bodies.clone();
        let (base_url, server) = spawn_mock_http(move |req_line, body| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                (
                    200,
                    r#"{"access_token":"tok","expires_in":7200}"#.to_string(),
                )
            } else if req_line.starts_with("POST /v2/groups/g1/messages ") {
                sb.lock().unwrap().push(body.clone());
                if body.contains("https://") || body.contains("github.com") {
                    (
                        400,
                        r#"{"code":40034101,"message":"不允许发送URL"}"#.to_string(),
                    )
                } else {
                    (200, r#"{"id":"defanged_ok"}"#.to_string())
                }
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        client.configure_markdown_override(Some(false));
        assert!(client.is_markdown_disabled());

        // First message with raw URL triggers 40034101 -> defangs & retries once with fresh msg_seq.
        let meta1 = client
            .send_message_with_meta(
                QqTarget::Group("g1"),
                "仓库 https://github.com/d3intran/agygram",
                "m_url_1",
            )
            .await
            .expect("defang retry must recover from 40034101");
        assert_eq!(meta1.id.as_deref(), Some("defanged_ok"));

        // Second message hits the short-lived `urls_blocked_until` cache and pre-defangs in 1 RTT.
        let meta2 = client
            .send_plain_message_with_meta(
                QqTarget::Group("g1"),
                "文档 https://example.org/guide",
                "m_url_2",
            )
            .await
            .expect("cached url block must pre-defang on first attempt");
        assert_eq!(meta2.id.as_deref(), Some("defanged_ok"));

        {
            let bodies = sent_bodies.lock().unwrap();
            assert_eq!(bodies.len(), 3);
            let first_val: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
            let retry_val: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
            let third_val: serde_json::Value = serde_json::from_str(&bodies[2]).unwrap();
            assert_eq!(first_val["msg_type"], 0);
            assert_eq!(retry_val["msg_type"], 0);
            assert_ne!(
                first_val["msg_seq"], retry_val["msg_seq"],
                "defanged retry must use a fresh msg_seq"
            );
            assert!(
                retry_val["content"]
                    .as_str()
                    .unwrap()
                    .contains("github\u{2024}com/d3intran/agygram")
            );
            assert!(
                third_val["content"]
                    .as_str()
                    .unwrap()
                    .contains("example\u{2024}org/guide")
            );
        }

        // When defang_urls is explicitly disabled, URL rejection returns Err without retrying.
        let client_no_defang = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        client_no_defang.configure_defang_urls(false);
        assert!(
            client_no_defang
                .send_plain_message_with_meta(
                    QqTarget::Group("g1"),
                    "仓库 https://github.com/d3intran/agygram",
                    "m_url_3",
                )
                .await
                .is_err()
        );

        server.abort();
    }

    #[tokio::test]
    async fn content_violation_40034006_skips_plain_retry_and_keeps_markdown() {
        assert!(is_content_violation_error(
            r#"{"code":40034006,"message":"消息内容违规"}"#
        ));
        assert!(!is_markdown_unsupported_rejection(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"code":999999,"message":"不支持外链发送"}"#
        ));
        assert!(!is_markdown_unsupported_rejection(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"code":40034006,"message":"消息内容违规"}"#
        ));

        let message_calls = Arc::new(AtomicUsize::new(0));
        let mc = message_calls.clone();
        let (base_url, server) = spawn_mock_http(move |req_line, _| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                (
                    200,
                    r#"{"access_token":"tok","expires_in":7200}"#.to_string(),
                )
            } else if req_line.starts_with("POST /v2/groups/g1/messages ") {
                mc.fetch_add(1, Ordering::SeqCst);
                (
                    400,
                    r#"{"code":40034006,"message":"消息内容违规"}"#.to_string(),
                )
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        let err = client
            .send_message_with_meta(QqTarget::Group("g1"), "**blocked**", "m_cv")
            .await
            .expect_err("40034006 must fail without plain-text retry");
        assert!(is_content_violation_anyhow(&err));
        assert_eq!(
            message_calls.load(Ordering::SeqCst),
            1,
            "40034006 must short-circuit without redundant plain-text retry"
        );
        assert!(!client.is_markdown_disabled());

        server.abort();
    }

    #[tokio::test]
    async fn proactive_503_is_not_retried_to_prevent_duplicates() {
        let message_calls = Arc::new(AtomicUsize::new(0));
        let mc = message_calls.clone();
        let (base_url, server) = spawn_mock_http(move |req_line, _| {
            if req_line.starts_with("POST /app/getAppAccessToken ") {
                (
                    200,
                    r#"{"access_token":"tok","expires_in":7200}"#.to_string(),
                )
            } else if req_line.starts_with("POST /v2/groups/g1/messages ") {
                mc.fetch_add(1, Ordering::SeqCst);
                (503, r#"{"message":"service unavailable"}"#.to_string())
            } else {
                (404, "{}".to_string())
            }
        })
        .await;

        let client = QqClient::new_for_test("id", "sec", &base_url, &base_url);
        assert!(
            client
                .send_plain_message_with_meta(QqTarget::Group("g1"), "proactive hi", "")
                .await
                .is_err()
        );
        assert_eq!(
            message_calls.load(Ordering::SeqCst),
            1,
            "proactive message (no msg_id/msg_seq) must not retry HTTP 503"
        );

        server.abort();
    }
}
