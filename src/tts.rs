use crate::text::{decode_html_entity, find_html_tag_end};
use anyhow::{Context, Result};
use bytes::{Bytes, BytesMut};
use serde::Serialize;
use std::borrow::Cow;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

const FISH_TTS_URL: &str = "https://api.fish.audio/v1/tts";
const FISH_TTS_MODEL: &str = "s2.1-pro-free";
const TTS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TTS_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TTS_RETRY_BACKOFF: Duration = Duration::from_millis(400);
const MAX_TTS_AUDIO_BYTES: usize = 5 * 1024 * 1024;
const MAX_TTS_ERROR_BYTES: usize = 4 * 1024;
const MAX_SPEECH_CHARS: usize = 450;
const MIN_SENTENCE_SNAP_CHARS: usize = MAX_SPEECH_CHARS / 2;

static TTS_HTTP_CLIENT_STATE: OnceLock<RwLock<(Option<String>, reqwest::Client)>> = OnceLock::new();

/// Audio container formats supported by Fish Audio TTS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtsFormat {
    Opus,
    Mp3,
    #[allow(dead_code)]
    Wav,
}

impl TtsFormat {
    #[inline]
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Opus => "opus",
            Self::Mp3 => "mp3",
            Self::Wav => "wav",
        }
    }
}

#[derive(Serialize)]
struct TtsRequest<'a> {
    text: &'a str,
    format: &'a str,
    temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    reference_id: Option<&'a str>,
}

fn build_tts_client(proxy_url: Option<&str>) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(5)
        .tcp_keepalive(Duration::from_secs(60))
        .tcp_nodelay(true)
        .connect_timeout(TTS_CONNECT_TIMEOUT)
        .timeout(TTS_REQUEST_TIMEOUT);

    if let Some(proxy) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        match reqwest::Proxy::all(proxy) {
            Ok(p) => {
                builder = builder.proxy(p);
            }
            Err(err) => {
                tracing::warn!("Invalid TTS proxy URL {:?}: {err}", proxy);
            }
        }
    }

    builder.build().unwrap_or_else(|err| {
        tracing::warn!("Failed to build TTS HTTP client: {err}; using default client");
        reqwest::Client::new()
    })
}

fn get_tts_client() -> reqwest::Client {
    let state = TTS_HTTP_CLIENT_STATE.get_or_init(|| RwLock::new((None, build_tts_client(None))));
    match state.read() {
        Ok(guard) => guard.1.clone(),
        Err(poisoned) => poisoned.into_inner().1.clone(),
    }
}

/// Configures an optional proxy URL for Fish Audio TTS HTTP requests.
pub fn configure_proxy(proxy_url: Option<&str>) {
    let normalized = proxy_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let state = TTS_HTTP_CLIENT_STATE
        .get_or_init(|| RwLock::new((normalized.clone(), build_tts_client(normalized.as_deref()))));
    let mut guard = match state.write() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.0 != normalized {
        guard.1 = build_tts_client(normalized.as_deref());
        guard.0 = normalized;
    }
}

#[inline]
fn is_retryable_tts_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
}

enum TtsBodyReadError {
    TooLarge(u64),
    Transport(reqwest::Error),
}

async fn read_response_bytes_bounded(
    mut res: reqwest::Response,
    max_bytes: usize,
) -> std::result::Result<Bytes, TtsBodyReadError> {
    if let Some(len) = res.content_length()
        && len > max_bytes as u64
    {
        return Err(TtsBodyReadError::TooLarge(len));
    }
    let initial_cap = res
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map_or(8192, |l| l.min(max_bytes).min(64 * 1024));
    let mut buf = BytesMut::with_capacity(initial_cap);
    while let Some(chunk) = res.chunk().await.map_err(TtsBodyReadError::Transport)? {
        let next_len = buf.len().saturating_add(chunk.len());
        if next_len > max_bytes {
            return Err(TtsBodyReadError::TooLarge(next_len as u64));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf.freeze())
}

async fn read_error_text_bounded(mut res: reqwest::Response, max_bytes: usize) -> String {
    let mut buf = Vec::with_capacity(max_bytes.min(1024));
    while let Ok(Some(chunk)) = res.chunk().await {
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= max_bytes {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Zero-copy Fish Audio TTS helper returning [`bytes::Bytes`].
///
/// Enforces a streaming 5 MiB audio ceiling (4 KiB on error responses), rejects 0-byte audio,
/// and retries once after a brief backoff on Fish Audio 5xx responses, connect/request timeouts,
/// or transient mid-body read failures.
///
/// # Errors
/// Returns an error if the cleaned text is empty, the response exceeds size bounds, or the Fish
/// Audio request fails.
pub async fn generate_speech_bytes(
    text: &str,
    api_key: &str,
    reference_id: Option<&str>,
    format: &str,
) -> Result<Bytes> {
    let client = get_tts_client();
    let clean_text = clean_text_for_speech(text);
    if clean_text.trim().is_empty() {
        anyhow::bail!("Text for TTS is empty");
    }

    let payload = TtsRequest {
        text: &clean_text,
        format,
        // Fish Audio treats temperature as the expressiveness dial (0.7 is the default);
        // 0.8 keeps pronunciation stable while giving the read more emotional variance.
        temperature: 0.8,
        reference_id: reference_id.map(str::trim).filter(|s| !s.is_empty()),
    };

    const MAX_ATTEMPTS: usize = 2;
    let mut last_err: Option<anyhow::Error> = None;

    for attempt in 0..MAX_ATTEMPTS {
        let send_res = client
            .post(FISH_TTS_URL)
            .bearer_auth(api_key)
            .header("model", FISH_TTS_MODEL)
            .json(&payload)
            .send()
            .await;

        let res = match send_res {
            Ok(res) => res,
            Err(err) => {
                let retryable = err.is_connect() || err.is_timeout();
                if attempt + 1 < MAX_ATTEMPTS && retryable {
                    tracing::warn!(
                        attempt = attempt + 1,
                        error = %err,
                        "Fish Audio TTS transient connect/timeout failure; retrying once"
                    );
                    tokio::time::sleep(TTS_RETRY_BACKOFF).await;
                    continue;
                }
                return Err(err).context("Failed to send TTS request to Fish Audio API");
            }
        };

        let status = res.status();
        if status.is_success() {
            match read_response_bytes_bounded(res, MAX_TTS_AUDIO_BYTES).await {
                Ok(audio) => {
                    if audio.is_empty() {
                        anyhow::bail!("Fish Audio API returned empty audio payload");
                    }
                    return Ok(audio);
                }
                Err(TtsBodyReadError::TooLarge(size)) => {
                    anyhow::bail!(
                        "Fish Audio TTS audio exceeded {MAX_TTS_AUDIO_BYTES}-byte limit ({size} bytes)"
                    );
                }
                Err(TtsBodyReadError::Transport(err)) => {
                    if attempt + 1 < MAX_ATTEMPTS {
                        tracing::warn!(
                            attempt = attempt + 1,
                            error = %err,
                            "Fish Audio TTS transient mid-body read error; retrying once"
                        );
                        last_err = Some(
                            anyhow::Error::new(err).context("Failed to read TTS response bytes"),
                        );
                        tokio::time::sleep(TTS_RETRY_BACKOFF).await;
                        continue;
                    }
                    return Err(err).context("Failed to read TTS response bytes");
                }
            }
        }

        let err_text = read_error_text_bounded(res, MAX_TTS_ERROR_BYTES).await;
        if attempt + 1 < MAX_ATTEMPTS && is_retryable_tts_status(status) {
            tracing::warn!(
                attempt = attempt + 1,
                status = %status,
                "Fish Audio TTS returned 5xx; retrying once"
            );
            last_err = Some(anyhow::anyhow!(
                "Fish Audio API error ({status}): {err_text}"
            ));
            tokio::time::sleep(TTS_RETRY_BACKOFF).await;
            continue;
        }
        anyhow::bail!("Fish Audio API error ({status}): {err_text}");
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Fish Audio TTS failed after retry")))
}

#[inline]
fn is_tool_log_prefix(trimmed: &str) -> bool {
    if trimmed.is_ascii() {
        return false;
    }
    const PREFIXES: &[&str] = &[
        "🛠️", "📖", "📝", "💻", "🔍", "🌐", "🤖", "⏰", "🎨", "🧭", "❓", "🛡️", "⏱", "🐝", "⚙️",
    ];
    PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

#[inline]
fn is_table_separator_or_box_border(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    let is_box_border = trimmed.chars().all(|c| {
        matches!(
            c,
            '┌' | '─' | '┬' | '┐' | '├' | '┼' | '┤' | '└' | '┴' | '┘' | ' '
        )
    });
    if is_box_border {
        return true;
    }
    if trimmed.contains('|') && trimmed.contains('-') {
        let is_gfm_sep = trimmed
            .bytes()
            .all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'));
        if is_gfm_sep {
            return true;
        }
    }
    // Horizontal rules (---, ***, ___, ───, ━━━)
    trimmed.len() >= 3
        && (trimmed.bytes().all(|b| b == b'-')
            || trimmed.bytes().all(|b| b == b'*')
            || trimmed.bytes().all(|b| b == b'_')
            || trimmed.chars().all(|c| matches!(c, '─' | '━')))
}

/// Returns `true` when `trimmed` looks like a raw JSON array line (`[{"...`, `["...`, `[1, 2]`,
/// `[[...`, `[]`, `[`) while keeping Markdown links (`[文档](url)`), Chinese tags (`[注意]`),
/// numbered labels (`[1] ...`), and Fish Audio emotion cues (`[calm]`).
fn is_json_array_line(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix('[') else {
        return false;
    };
    let inner = rest.trim_start();
    if inner.is_empty() || inner == "]" {
        return true;
    }
    if inner.starts_with('{') || inner.starts_with('"') {
        return true;
    }
    if let Some(nested_raw) = inner.strip_prefix('[') {
        let nested = nested_raw.trim_start();
        if nested.is_empty()
            || matches!(
                nested.as_bytes().first(),
                Some(b'{' | b'"' | b'[' | b']' | b'-' | b'0'..=b'9')
            )
        {
            return true;
        }
    }
    if trimmed.ends_with(']')
        && matches!(
            inner.as_bytes().first(),
            Some(b'-' | b'0'..=b'9' | b't' | b'f' | b'n')
        )
        && serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_ok()
    {
        return true;
    }
    false
}

/// Finds the byte offset right after the last sentence boundary (`。！？.!?`) at or after
/// `min_chars` characters, skipping ASCII periods inside decimals/versions/filenames (`1.8.0`).
fn find_sentence_boundary_cut(s: &str, min_chars: usize) -> Option<usize> {
    let mut last_cut: Option<usize> = None;
    let mut char_count = 0usize;
    let mut iter = s.char_indices().peekable();

    while let Some((idx, ch)) = iter.next() {
        char_count += 1;
        let end = idx + ch.len_utf8();
        let is_boundary = match ch {
            '。' | '！' | '？' | '!' | '?' => true,
            '.' => iter.peek().is_none_or(|&(_, next)| {
                next.is_whitespace() || matches!(next, '"' | '\'' | ')' | '）' | '”' | '」')
            }),
            _ => false,
        };
        if is_boundary && char_count >= min_chars {
            let mut cut = end;
            if let Some(&(next_idx, next_ch)) = iter.peek()
                && matches!(next_ch, '"' | '\'' | ')' | '）' | '”' | '」')
            {
                cut = next_idx + next_ch.len_utf8();
            }
            last_cut = Some(cut);
        }
    }

    last_cut
}

/// Cleans a single non-code line of HTML tags, HTML entities, Markdown `[Title](url)` links,
/// bold/italic/strikethrough/spoiler delimiters, and table cell pipes into natural speech text.
fn clean_speech_line(clean_prefix: &str, out: &mut String) {
    out.clear();
    let trimmed_pipes = clean_prefix.trim_matches(['|', '│']).trim();
    let is_table_row = (clean_prefix.starts_with('|') || clean_prefix.starts_with('│'))
        && (trimmed_pipes.contains('|') || trimmed_pipes.contains('│'));

    let bytes = trimmed_pipes.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // Strip Markdown image `!` prefix before `[alt](url)` and turn `[label](url)` into `label`.
        if bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'[') {
            i += 1;
            continue;
        }
        if bytes[i] == b'['
            && let Some(close_bracket_rel) = trimmed_pipes[i + 1..].find(']')
        {
            let label = &trimmed_pipes[i + 1..i + 1 + close_bracket_rel];
            let after_bracket = i + 1 + close_bracket_rel + 1;
            if bytes.get(after_bracket) == Some(&b'(') {
                let mut depth = 1usize;
                let mut end_paren: Option<usize> = None;
                let mut scan = after_bracket + 1;
                while scan < bytes.len() {
                    match bytes[scan] {
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                end_paren = Some(scan);
                                break;
                            }
                        }
                        _ => {}
                    }
                    scan += 1;
                }
                if let Some(close_paren) = end_paren {
                    out.push_str(label.trim());
                    i = close_paren + 1;
                    continue;
                }
            }
        }

        if bytes[i] == b'<' {
            if let Some(end) = find_html_tag_end(&trimmed_pipes[i + 1..]) {
                i = i + 1 + end + 1;
                continue;
            }
            out.push('<');
            i += 1;
            continue;
        }

        if bytes[i] == b'&'
            && let Some((decoded, ent_len)) = decode_html_entity(&trimmed_pipes[i..])
        {
            out.push(decoded);
            i += ent_len;
            continue;
        }

        if matches!(bytes[i], b'`' | b'~') {
            i += 1;
            continue;
        }

        if matches!(bytes[i], b'*' | b'_' | b'|') && bytes.get(i + 1) == Some(&bytes[i]) {
            i += 2;
            continue;
        }
        if bytes[i] == b'*' {
            i += 1;
            continue;
        }

        if is_table_row && (bytes[i] == b'|' || trimmed_pipes[i..].starts_with('│')) {
            let trimmed_out = out.trim_end().len();
            out.truncate(trimmed_out);
            if !out.is_empty() && !out.ends_with(['，', ',', ' ']) {
                out.push('，');
            }
            i += if bytes[i] == b'|' {
                1
            } else {
                '│'.len_utf8()
            };
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            continue;
        }

        let Some(ch) = trimmed_pipes[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
}

/// High-performance text cleaner for TTS:
/// Strips code blocks, tool headers, tables borders, links' raw URLs, markdown syntax,
/// and valid HTML tags in a single pass, stopping early once the 450-char spoken ceiling is reached.
#[must_use]
pub fn clean_text_for_speech(text: &str) -> String {
    let mut result = String::with_capacity(text.len().min(512));
    let mut open_fence: Option<(u8, usize)> = None;
    let mut line_buf = String::with_capacity(128);
    let mut total_chars = 0usize;

    for line in text.lines() {
        if let Some((f_byte, f_len)) = open_fence {
            if is_code_fence_closer(line, f_byte, f_len) {
                open_fence = None;
            }
            continue;
        }
        if let Some(opened) = parse_code_fence_opener(line) {
            open_fence = Some(opened);
            continue;
        }

        let trimmed = line.trim();

        // Skip URLs, tool logs, table dividers, raw JSON objects/arrays.
        if trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
            || is_tool_log_prefix(trimmed)
            || is_table_separator_or_box_border(trimmed)
            || trimmed.starts_with('{')
            || is_json_array_line(trimmed)
        {
            continue;
        }

        // Strip Markdown headers/bullets/quote bars
        let clean_prefix = trimmed
            .trim_start_matches(['#', '*', '-', '•', '>', '▎', '▫', '▪'])
            .trim();
        if clean_prefix.is_empty() {
            continue;
        }

        let without_kaomoji = strip_kaomoji_for_tts(clean_prefix);
        if without_kaomoji.trim().is_empty() {
            continue;
        }

        clean_speech_line(&without_kaomoji, &mut line_buf);

        let cleaned = line_buf.trim();
        if !cleaned.is_empty() {
            if !result.is_empty() {
                result.push(' ');
                total_chars += 1;
            }
            result.push_str(cleaned);
            total_chars += cleaned.chars().count();
            if total_chars > MAX_SPEECH_CHARS {
                break;
            }
        }
    }

    let mut snapped_to_sentence = false;
    if total_chars > MAX_SPEECH_CHARS {
        if let Some((cut, _)) = result.char_indices().nth(MAX_SPEECH_CHARS) {
            result.truncate(cut);
        }
        // Do not hand the engine half an emotion cue such as `[excited`; drop the dangling tag.
        if let Some(open) = result.rfind('[')
            && !result[open..].contains(']')
        {
            result.truncate(open);
        }
        if let Some(sentence_end) = find_sentence_boundary_cut(&result, MIN_SENTENCE_SNAP_CHARS) {
            result.truncate(sentence_end);
            snapped_to_sentence = true;
        }
    }

    let trimmed_len = result.trim_end().len();
    result.truncate(trimmed_len);
    if total_chars > MAX_SPEECH_CHARS && !snapped_to_sentence {
        result.push_str("...");
    }
    result
}

/// Explicit allowlist of Fish Audio S1/S2 emotion, tone, vocal reaction, and prosody tags.
/// Using an explicit allowlist avoids corrupting normal prose/code/TOML bracket tokens such as
/// `[dependencies]`, `[default]`, `[i]`, `[key]`, `[info]`, or `[x]`.
#[inline]
#[must_use]
pub(crate) fn is_emotion_tag(tag: &str) -> bool {
    matches!(
        tag,
        // Core & extended emotions
        "happy"
            | "sad"
            | "angry"
            | "excited"
            | "calm"
            | "nervous"
            | "confident"
            | "surprised"
            | "satisfied"
            | "delighted"
            | "scared"
            | "worried"
            | "upset"
            | "frustrated"
            | "depressed"
            | "empathetic"
            | "embarrassed"
            | "disgusted"
            | "moved"
            | "proud"
            | "relaxed"
            | "grateful"
            | "curious"
            | "sarcastic"
            | "joyful"
            | "anxious"
            | "confused"
            | "bored"
            | "sincere"
            | "neutral"
            | "serious"
            | "cheerful"
            | "playful"
            | "gentle"
            | "tender"
            | "warm"
            | "cold"
            | "firm"
            | "hopeful"
            | "relieved"
            | "amused"
            | "annoyed"
            | "ashamed"
            | "guilty"
            | "jealous"
            | "lonely"
            | "nostalgic"
            | "romantic"
            | "shy"
            | "tired"
            | "sleepy"
            | "determined"
            | "hesitant"
            | "skeptical"
            | "sympathetic"
            | "apologetic"
            | "affectionate"
            | "enthusiastic"
            | "passionate"
            | "dramatic"
            | "melancholic"
            | "fearful"
            | "terrified"
            | "furious"
            | "enraged"
            | "heartbroken"
            | "ecstatic"
            | "astonished"
            | "shocked"
            | "panicked"
            | "indifferent"
            | "disdainful"
            | "contemptuous"
            | "smug"
            | "teasing"
            | "flirty"
            | "coy"
            | "humble"
            | "respectful"
            | "reverent"
            | "solemn"
            | "urgent"
            | "commanding"
            | "persuasive"
            | "encouraging"
            | "reassuring"
            | "comforting"
            | "soothing"
            | "dreamy"
            | "wistful"
            | "bittersweet"
            | "ironic"
            | "dry"
            | "deadpan"
            | "cynical"
            | "bitter"
            | "resentful"
            | "defensive"
            | "impatient"
            | "exasperated"
            | "overwhelmed"
            | "exhausted"
            | "numb"
            | "vulnerable"
            | "insecure"
            | "awkward"
            | "sheepish"
            | "cautious"
            | "suspicious"
            | "guarded"
            | "curt"
            | "blunt"
            | "stern"
            | "harsh"
            | "fierce"
            | "menacing"
            | "sinister"
            | "eerie"
            | "mysterious"
            | "whimsical"
            | "mischievous"
            | "cheery"
            | "upbeat"
            | "lively"
            | "energetic"
            | "spirited"
            | "jubilant"
            | "triumphant"
            | "elated"
            | "thrilled"
            | "content"
            | "peaceful"
            | "serene"
            | "tranquil"
            | "composed"
            | "stoic"
            | "focused"
            | "thoughtful"
            | "reflective"
            | "pensive"
            | "contemplative"
            | "intrigued"
            | "fascinated"
            | "awed"
            | "impressed"
            | "appreciative"
            | "touched"
            | "deeply moved"
            // Vocal reactions & non-verbal effects
            | "laughing"
            | "chuckling"
            | "sobbing"
            | "crying"
            | "crying loudly"
            | "sighing"
            | "groaning"
            | "panting"
            | "gasping"
            | "yawning"
            | "snoring"
            | "whispering"
            | "shouting"
            | "screaming"
            | "singing"
            | "humming"
            | "giggling"
            | "snickering"
            | "cackling"
            | "weeping"
            | "whimpering"
            | "sniffing"
            | "sniffling"
            | "coughing"
            | "sneezing"
            | "clearing throat"
            | "clear throat"
            | "gulping"
            | "swallowing"
            | "mumbling"
            | "muttering"
            | "stuttering"
            | "stammering"
            | "cheering"
            | "clapping"
            | "applauding"
            | "booing"
            | "hissing"
            | "growling"
            | "snarling"
            | "purring"
            | "kissing"
            | "smacking lips"
            | "clicking tongue"
            | "whistling"
            | "blowing"
            | "inhaling"
            | "exhaling"
            | "deep breath"
            | "heavy breathing"
            | "laugh"
            | "chuckle"
            | "giggle"
            | "snicker"
            | "sigh"
            | "gasp"
            | "groan"
            | "yawn"
            | "cough"
            | "sneeze"
            | "sob"
            | "cry"
            | "whisper"
            | "shout"
            | "scream"
            | "breath"
            | "breathe"
            | "pant"
            | "chuckle softly"
            | "laugh softly"
            | "laughing out loud"
            | "soft laugh"
            | "light chuckle"
            | "quiet sigh"
            | "deep sigh"
            | "sharp inhale"
            | "sharp gasp"
            | "audience laughing"
            | "background laughter"
            | "crowd cheering"
            | "laughter"
            | "applause"
            | "music"
            // Tone, delivery, intensity & prosody controls
            | "soft tone"
            | "in a hurry tone"
            | "shouting tone"
            | "whispering tone"
            | "low tone"
            | "high tone"
            | "gentle tone"
            | "warm tone"
            | "cold tone"
            | "serious tone"
            | "playful tone"
            | "sarcastic tone"
            | "angry tone"
            | "sad tone"
            | "happy tone"
            | "excited tone"
            | "calm tone"
            | "nervous tone"
            | "confident tone"
            | "urgent tone"
            | "flat tone"
            | "monotone"
            | "soft-spoken"
            | "softly"
            | "loudly"
            | "slowly"
            | "quickly"
            | "fast"
            | "slow"
            | "quietly"
            | "gently"
            | "firmly"
            | "warmly"
            | "coldly"
            | "sarcastically"
            | "playfully"
            | "seriously"
            | "urgently"
            | "hesitantly"
            | "tenderly"
            | "cheerfully"
            | "sadly"
            | "angrily"
            | "happily"
            | "nervously"
            | "confidently"
            | "curiously"
            | "empathetically"
            | "dramatically"
            | "monotonously"
            | "emphasis"
            | "emphasize"
            | "stressed"
            | "pause"
            | "short pause"
            | "long pause"
            | "brief pause"
            | "beat"
            | "break"
            | "short break"
            | "long break"
            | "silence"
            | "super happy"
            | "very happy"
            | "very excited"
            | "very sad"
            | "very angry"
            | "very calm"
            | "slightly sad"
            | "slightly angry"
            | "slightly happy"
            | "slightly nervous"
            | "a bit nervous"
            | "a bit sad"
            | "a little excited"
    )
}

fn parse_code_fence_opener(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start_matches([' ', '\t', '>']);
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    if count < 3 {
        return None;
    }
    if first == b'`' && trimmed.as_bytes()[count..].contains(&b'`') {
        return None;
    }
    Some((first, count))
}

fn is_code_fence_closer(line: &str, fence_byte: u8, min_len: usize) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t', '>']);
    let count = trimmed.bytes().take_while(|&b| b == fence_byte).count();
    count >= min_len && trimmed[count..].trim_matches([' ', '\t', '\r']).is_empty()
}

/// Finds the byte index immediately after the matching closing backtick run of exact length `ticks`
/// starting from `after_open` (no newline crossing for inline code spans).
fn find_inline_code_end(s: &str, after_open: usize, ticks: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = after_open;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            return None;
        }
        if bytes[i] == b'`' {
            let run_start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            if i - run_start == ticks {
                return Some(i);
            }
            continue;
        }
        i += 1;
    }
    None
}

/// Returns `true` when `s[after_bracket..]` begins a Markdown link destination `(...)` on the same
/// line, so `[calm](https://example.com)` is preserved as a link rather than stripped as a cue.
fn is_markdown_link_dest(s: &str, after_bracket: usize) -> bool {
    let bytes = s.as_bytes();
    if bytes.get(after_bracket) != Some(&b'(') {
        return false;
    }
    let mut depth = 1usize;
    let mut i = after_bracket + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => return false,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return i > after_bracket + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Strips allowlisted Fish Audio emotion cues (`[calm]`, `[happy]`, etc.) while leaving fenced
/// code blocks (```` ``` ```` / `~~~`), inline code spans (`` `...` ``), Markdown links
/// (`[label](url)`), and non-emotion bracket tokens (`[dependencies]`, `[i]`, `[x]`) intact.
/// Borrows without allocating whenever no emotion tags are stripped.
#[must_use]
pub(crate) fn strip_emotion_tags(text: &str) -> Cow<'_, str> {
    let trimmed = text.trim();
    if !trimmed.contains('[') {
        return Cow::Borrowed(trimmed);
    }

    let bytes = trimmed.as_bytes();
    let mut out: Option<String> = None;
    let mut copied_up_to = 0usize;
    let mut i = 0usize;
    let mut at_line_start = true;
    let mut open_fence: Option<(u8, usize)> = None;

    while i < bytes.len() {
        if at_line_start {
            let line_end = trimmed[i..].find('\n').map_or(bytes.len(), |rel| i + rel);
            let line = &trimmed[i..line_end];
            if let Some((f_byte, f_len)) = open_fence {
                if is_code_fence_closer(line, f_byte, f_len) {
                    open_fence = None;
                }
                i = (line_end + 1).min(bytes.len());
                at_line_start = true;
                continue;
            }
            if let Some(opened) = parse_code_fence_opener(line) {
                open_fence = Some(opened);
                i = (line_end + 1).min(bytes.len());
                at_line_start = true;
                continue;
            }
            at_line_start = false;
        }

        match bytes[i] {
            b'\n' => {
                i += 1;
                at_line_start = true;
            }
            b'`' => {
                let run_start = i;
                while i < bytes.len() && bytes[i] == b'`' {
                    i += 1;
                }
                let ticks = i - run_start;
                if let Some(code_end) = find_inline_code_end(trimmed, i, ticks) {
                    i = code_end;
                }
            }
            b'[' => {
                let after = &trimmed[i + 1..];
                let Some(delim_pos) = after.find(['[', ']', '\n', '`']) else {
                    break;
                };
                match after.as_bytes()[delim_pos] {
                    b']' => {
                        let tag = &after[..delim_pos];
                        let after_close = i + 1 + delim_pos + 1;
                        if is_emotion_tag(tag) && !is_markdown_link_dest(trimmed, after_close) {
                            let buf =
                                out.get_or_insert_with(|| String::with_capacity(trimmed.len()));
                            buf.push_str(&trimmed[copied_up_to..i]);
                            copied_up_to = after_close;
                        }
                        i = after_close;
                    }
                    b'[' => {
                        // Advance to the inner `[` so `[outer [calm]]` still finds `[calm]`.
                        i = i + 1 + delim_pos;
                    }
                    b'`' => {
                        i = i + 1 + delim_pos;
                    }
                    _ => {
                        // Newline before closing `]`.
                        i = i + 1 + delim_pos + 1;
                        at_line_start = true;
                    }
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    match out {
        None => Cow::Borrowed(trimmed),
        Some(mut buf) => {
            buf.push_str(&trimmed[copied_up_to..]);
            Cow::Owned(buf.trim().to_string())
        }
    }
}

#[inline]
fn is_cjk_han(c: char) -> bool {
    matches!(
        c,
        '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}'
    )
}

#[inline]
fn is_kaomoji_distinctive_char(c: char) -> bool {
    matches!(
        c,
        // Combining diacritical marks (e.g. `•̀` in `(｡•̀ᴗ-)✧`)
        '\u{0300}'
            ..='\u{036F}'
            // Halfwidth katakana marks / arms (`｡`, `･`, `ﾟ`, `ﾉ`, `ヽ`, etc.)
            | '｡'
            | '･'
            | 'ﾟ'
            | 'ﾉ'
            | 'ヽ'
            | 'ヾ'
            | 'ｰ'
            // Phonetic / modifier letters commonly used for mouths & cheeks
            | 'ᴗ'
            | 'ᴥ'
            | 'ᵕ'
            | '꒳'
            | 'ᗜ'
            | 'ᗢ'
            | 'ᐕ'
            | 'ᐞ'
            | 'ᐤ'
            | 'ˊ'
            | 'ˋ'
            | 'ˆ'
            | 'ˇ'
            | '˘'
            | '˙'
            | '˚'
            | '˜'
            | '˶'
            | '˃'
            | '˂'
            | '˄'
            | '˅'
            // Greek / Cyrillic / Kannada / Arabic / Thai kaomoji glyphs
            | 'ω'
            | 'Ω'
            | 'ε'
            | 'з'
            | 'З'
            | 'д'
            | 'Д'
            | 'ф'
            | 'Ф'
            | 'ж'
            | 'Ж'
            | 'θ'
            | 'Θ'
            | 'σ'
            | 'Σ'
            | 'υ'
            | 'Υ'
            | 'ψ'
            | 'Ψ'
            | 'φ'
            | 'Φ'
            | 'ಥ'
            | 'ಠ'
            | 'ರ'
            | 'ง'
            | 'و'
            | '٩'
            | '۶'
            // Geometric shapes / math / box drawing / Japanese kana used in faces
            | '▽'
            | '△'
            | '▼'
            | '▲'
            | '□'
            | '■'
            | '○'
            | '●'
            | '◎'
            | '◇'
            | '◆'
            | '☆'
            | '★'
            | '✧'
            | '✦'
            | '♡'
            | '♥'
            | '❤'
            | '≧'
            | '≦'
            | '∀'
            | '∃'
            | '∇'
            | '∠'
            | '⌒'
            | '∩'
            | '∪'
            | '≡'
            | '⊙'
            | '⊕'
            | '⊗'
            | '•'
            | '・'
            | '°'
            | '´'
            | '｀'
            | '￣'
            | '＿'
            | '＾'
            | '﹏'
            | '︿'
            | '﹀'
            | '︶'
            | '︵'
            | '╭'
            | '╮'
            | '╰'
            | '╯'
            | '╥'
            | '╦'
            | '╩'
            | '┻'
            | '┳'
            | '┃'
            | '━'
            | '┐'
            | '┌'
            | '└'
            | '┘'
            | '彡'
            | 'ミ'
            | 'っ'
            | 'つ'
            | 'づ'
            | 'ノ'
            | 'ヮ'
            | 'へ'
            | 'ヘ'
            | 'ツ'
            | 'シ'
            | '益'
            | '皿'
            | '✿'
            | '❀'
            | '♪'
            | '♫'
            | '♬'
            | '¬'
    )
}

#[inline]
fn is_kaomoji_arm_or_decor(c: char) -> bool {
    matches!(
        c,
        '╮' | '╭'
            | '╰'
            | '╯'
            | 'ヽ'
            | 'ヾ'
            | 'ﾉ'
            | 'ノ'
            | '┐'
            | '┌'
            | '└'
            | '┘'
            | '٩'
            | 'و'
            | '۶'
            | 'ง'
            | 'づ'
            | 'つ'
            | 'っ'
            | 'ミ'
            | '彡'
            | '✧'
            | '✦'
            | '☆'
            | '★'
            | '♪'
            | '♫'
            | '♬'
            | '♡'
            | '♥'
            | '❤'
            | '✿'
            | '❀'
            | '❁'
            | '°'
            | 'ﾟ'
            | '｡'
            | '･'
            | '・'
            | '︵'
            | '︶'
            | '┻'
            | '━'
            | '┳'
            | '─'
            | '¯'
            | '_'
            | '\\'
            | '/'
            | '~'
            | '～'
            | '*'
            | '+'
            | 'σ'
            | 'ς'
            | 'ε'
            | 'з'
    )
}

#[inline]
fn is_ascii_kaomoji_sym(c: char) -> bool {
    matches!(
        c,
        '^' | '*' | '_' | '~' | ';' | '>' | '<' | '=' | '@' | '\'' | '`' | '-' | '.' | ':'
    )
}

/// Returns `true` when the interior of `(...)` / `（...）` looks like a Japanese/Unicode or
/// ASCII kaomoji face rather than normal prose, Chinese explanations, numbers, or code.
fn is_kaomoji_interior(inner: &str) -> bool {
    let char_count = inner.chars().count();
    if char_count == 0 || char_count > 20 {
        return false;
    }

    let mut distinctive = 0usize;
    let mut ascii_letters = 0usize;
    let mut ascii_sym = 0usize;

    for c in inner.chars() {
        if c == '\n' || c == '\r' || c.is_ascii_digit() {
            return false;
        }
        if is_cjk_han(c) && !matches!(c, '皿' | '益') {
            return false;
        }
        if is_kaomoji_distinctive_char(c) {
            distinctive += 1;
        } else if c.is_ascii_alphabetic() {
            ascii_letters += 1;
        } else if is_ascii_kaomoji_sym(c) {
            ascii_sym += 1;
        } else if !c.is_whitespace()
            && matches!(c, '！' | '？' | '，' | '。' | '：' | '；' | ',' | '?' | '!')
        {
            // Normal sentence punctuation rarely appears inside faces; reject to stay conservative.
            return false;
        }
    }

    // Single-char `(ツ)` / `(シ)` only when flanked by arms (handled by caller if needed),
    // otherwise require at least 2 chars.
    if char_count == 1 {
        return matches!(inner, "ツ" | "シ");
    }

    if distinctive >= 1 && ascii_letters <= 2 {
        // Reject rare false positives where a single Unicode symbol sits next to normal words.
        if inner.chars().any(char::is_whitespace) && distinctive < 2 {
            return false;
        }
        return true;
    }

    // Strict ASCII-only kaomoji detection: e.g. `^_^`, `>_<`, `-_-`, `T_T`, `o_o`, `O_O`, `*_*`, `;_;`, `^o^`.
    if !inner.chars().any(char::is_whitespace) {
        if ascii_sym >= 2 && ascii_letters <= 1 {
            return true;
        }
        if char_count == 3 {
            let mut chs = inner.chars();
            if let (Some(a), Some(mid), Some(b)) = (chs.next(), chs.next(), chs.next())
                && mid == '_'
                && a == b
                && matches!(
                    a,
                    'T' | 'o' | 'O' | 'x' | 'X' | 'q' | 'Q' | 'u' | 'U' | 'v' | 'V'
                )
            {
                return true;
            }
        }
    }

    false
}

fn is_table_flip_char(c: char) -> bool {
    matches!(c, '┻' | '━' | '┳' | '─' | '┬' | '┴' | '彡' | 'ミ' | '︵')
}

/// Strips Japanese/Unicode and ASCII kaomoji (e.g. `(｡•̀ᴗ-)✧`, `(≧▽≦)`, `(*^▽^*)`,
/// `(´･ω･`)`, `(╯°□°）╯︵ ┻━┻`, `╮(╯▽╰)╭`, `(o´ω`o)ﾉ`) before Fish Audio TTS synthesis so
/// spoken replies don't vocalize decorative symbols while normal text replies keep them intact.
#[must_use]
pub fn strip_kaomoji_for_tts(text: &str) -> Cow<'_, str> {
    if !text.contains(['(', '（']) {
        return Cow::Borrowed(text);
    }

    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut removed_any = false;
    let bytes = text.as_bytes();

    while i < bytes.len() {
        let Some(ch) = text[i..].chars().next() else {
            break;
        };

        if ch == '(' || ch == '（' {
            let open_len = ch.len_utf8();
            let after_open = i + open_len;
            // Search for the nearest closing `)` or `）` (supporting mixed `(╯°□°）`).
            let mut close_info: Option<(usize, usize)> = None;
            for (rel, c2) in text[after_open..].char_indices() {
                if c2 == '\n' || c2 == '(' || c2 == '（' {
                    break;
                }
                if c2 == ')' || c2 == '）' {
                    close_info = Some((after_open + rel, c2.len_utf8()));
                    break;
                }
            }

            if let Some((close_idx, close_len)) = close_info {
                let inner = &text[after_open..close_idx];
                if is_kaomoji_interior(inner) {
                    // Trim any immediately attached left arm/decor characters already pushed to `out`.
                    let mut trim_len = out.len();
                    let mut left_decor_chars = 0usize;
                    for (idx, prev_ch) in out.char_indices().rev() {
                        if left_decor_chars < 4 && is_kaomoji_arm_or_decor(prev_ch) {
                            trim_len = idx;
                            left_decor_chars += 1;
                        } else {
                            break;
                        }
                    }
                    // Single-char `(ツ)` requires flanking arms to avoid stripping normal parenthetical kana.
                    let single_kana = inner.chars().count() == 1;
                    let mut next_i = close_idx + close_len;
                    let mut right_decor_chars = 0usize;
                    while next_i < bytes.len() && right_decor_chars < 6 {
                        let Some(rc) = text[next_i..].chars().next() else {
                            break;
                        };
                        if is_kaomoji_arm_or_decor(rc) {
                            next_i += rc.len_utf8();
                            right_decor_chars += 1;
                        } else {
                            break;
                        }
                    }

                    // Consume trailing table-flip glyph run after optional space (e.g. `╯︵ ┻━┻`).
                    if right_decor_chars > 0 {
                        let mut probe = next_i;
                        while probe < bytes.len() && bytes[probe] == b' ' {
                            probe += 1;
                        }
                        let table_start = probe;
                        let mut table_chars = 0usize;
                        while probe < bytes.len() && table_chars < 8 {
                            let Some(tc) = text[probe..].chars().next() else {
                                break;
                            };
                            if is_table_flip_char(tc) {
                                probe += tc.len_utf8();
                                table_chars += 1;
                            } else {
                                break;
                            }
                        }
                        if table_chars >= 2 && probe > table_start {
                            next_i = probe;
                        }
                    }

                    if !single_kana || left_decor_chars > 0 || right_decor_chars > 0 {
                        removed_any = true;
                        out.truncate(trim_len);
                        // Collapse duplicate space when kaomoji sat between words, or drop orphaned
                        // space right before fullwidth CJK sentence punctuation.
                        if out.ends_with(' ') {
                            if text[next_i..].starts_with(' ') {
                                next_i += 1;
                            } else if text[next_i..].chars().next().is_some_and(|c| {
                                matches!(c, '！' | '。' | '？' | '，' | '；' | '：')
                            }) {
                                out.pop();
                            }
                        }
                        i = next_i;
                        continue;
                    }
                }
            }
        }

        out.push(ch);
        i += ch.len_utf8();
    }

    if !removed_any {
        Cow::Borrowed(text.trim())
    } else {
        Cow::Owned(out.trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_emotion_tag_validation() {
        assert!(is_emotion_tag("calm"));
        assert!(is_emotion_tag("in a hurry tone"));
        assert!(is_emotion_tag("soft-spoken"));
        assert!(is_emotion_tag("crying loudly"));
        assert!(is_emotion_tag("emphasis"));
        assert!(is_emotion_tag("break"));
        assert!(is_emotion_tag("clear throat"));
        // Non-emotion prose/code/TOML bracket tokens MUST NOT match.
        assert!(!is_emotion_tag(""));
        assert!(!is_emotion_tag("UPPERCASE"));
        assert!(!is_emotion_tag("123"));
        assert!(!is_emotion_tag("{\"tool\":\"x\"}"));
        assert!(!is_emotion_tag("dependencies"));
        assert!(!is_emotion_tag("default"));
        assert!(!is_emotion_tag("i"));
        assert!(!is_emotion_tag("key"));
        assert!(!is_emotion_tag("x"));
        assert!(!is_emotion_tag("info"));
        assert!(!is_emotion_tag("don't shout"));
        assert!(!is_emotion_tag(&"a".repeat(33)));
    }

    #[test]
    fn test_strip_emotion_tags_preserves_code_links_and_non_emotion_brackets() {
        // Strips real Fish Audio emotion cues outside code/links.
        assert_eq!(
            strip_emotion_tags("[calm]先说结论。[excited][emphasis]太好了！"),
            "先说结论。太好了！"
        );
        // Preserves TOML headers, array indices, checkboxes, and arbitrary lowercase brackets.
        let toml_and_code = "[dependencies]\nserde = \"1.0\"\n- [x] done\nval = arr[i]";
        let res = strip_emotion_tags(toml_and_code);
        assert_eq!(res, toml_and_code);
        assert!(matches!(res, Cow::Borrowed(_)));

        // Skips fenced code blocks even if they contain `[calm]`.
        let fenced = "前文 [calm]正常。\n```toml\n[calm]\n[happy]\n```\n后文 [happy]完成。";
        assert_eq!(
            strip_emotion_tags(fenced),
            "前文 正常。\n```toml\n[calm]\n[happy]\n```\n后文 完成。"
        );

        // Skips inline code spans even if they contain `[calm]`.
        let inline = "使用 `[calm]` 标签，[happy]这样更自然。";
        assert_eq!(
            strip_emotion_tags(inline),
            "使用 `[calm]` 标签，这样更自然。"
        );

        // Skips Markdown links whose label happens to be an emotion word.
        let link = "查看 [calm](https://example.com/calm) 文档，[excited]很有用！";
        assert_eq!(
            strip_emotion_tags(link),
            "查看 [calm](https://example.com/calm) 文档，很有用！"
        );
    }

    #[test]
    fn test_strip_kaomoji_for_tts_removes_kaomoji_and_keeps_normal_parens() {
        assert_eq!(strip_kaomoji_for_tts("好的呀 (｡•̀ᴗ-)✧"), "好的呀");
        assert_eq!(
            strip_kaomoji_for_tts("太棒了 (≧▽≦) 真的！"),
            "太棒了 真的！"
        );
        assert_eq!(strip_kaomoji_for_tts("谢谢 (*^▽^*)"), "谢谢");
        assert_eq!(strip_kaomoji_for_tts("嗯嗯 (´･ω･`) 明白"), "嗯嗯 明白");
        assert_eq!(
            strip_kaomoji_for_tts("气死我了 (╯°□°）╯︵ ┻━┻ 算了"),
            "气死我了 算了"
        );
        assert_eq!(strip_kaomoji_for_tts("没办法 ╮(╯▽╰)╭"), "没办法");
        assert_eq!(strip_kaomoji_for_tts("晚安 (o´ω`o)ﾉ"), "晚安");
        assert_eq!(strip_kaomoji_for_tts("摊手 ¯\\_(ツ)_/¯ 结束"), "摊手 结束");
        assert_eq!(strip_kaomoji_for_tts("加油 (^_^) (T_T)"), "加油");

        // Normal Chinese/English/code/math/version parentheticals MUST remain untouched.
        let untouched = strip_kaomoji_for_tts("版本 (v1.9.0) 已发布（包含重要修复）。");
        assert_eq!(untouched, "版本 (v1.9.0) 已发布（包含重要修复）。");
        assert!(matches!(untouched, Cow::Borrowed(_)));
        assert!(matches!(
            strip_kaomoji_for_tts("纯文本不含括号"),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            strip_kaomoji_for_tts("气温 (20°C) 适合出行，函数 foo(a_b) 正常。"),
            "气温 (20°C) 适合出行，函数 foo(a_b) 正常。"
        );
        assert_eq!(
            strip_kaomoji_for_tts("查看 [文档](https://example.com/guide) 说明"),
            "查看 [文档](https://example.com/guide) 说明"
        );

        // Integrated into clean_text_for_speech while preserving emotion cues.
        let spoken = clean_text_for_speech("[happy]前辈你好呀 (｡•̀ᴗ-)✧ 今天也要加油 (*^▽^*)！");
        assert_eq!(spoken, "[happy]前辈你好呀 今天也要加油！");
    }

    #[test]
    fn test_clean_text_for_speech_basic() {
        let input = "# 标题\n这是一个 <b>加粗</b> 测试，以及一段 `代码`。\n```rust\nfn main() {}\n```\n结束。";
        let cleaned = clean_text_for_speech(input);
        assert_eq!(cleaned, "标题 这是一个 加粗 测试，以及一段 代码。 结束。");

        // Also skip tilde fences and 4-backtick outer fences containing 3-backtick inner lines.
        let nested_fences =
            "前文。\n~~~python\nprint('skip')\n~~~\n中段。\n````md\n```\ninner code\n```\n````\n尾声。";
        assert_eq!(clean_text_for_speech(nested_fences), "前文。 中段。 尾声。");
    }

    #[test]
    fn test_clean_text_filters_tool_and_urls() {
        let input = "🛠️ Executing: view_file\nhttps://example.com\n正常回复内容。";
        let cleaned = clean_text_for_speech(input);
        assert_eq!(cleaned, "正常回复内容。");
    }

    #[test]
    fn test_clean_text_keeps_emotion_cues_links_and_tags_but_drops_json() {
        let input = "\
[calm]先说结论。
[very excited]这个结果太棒了！
[文档](https://example.com/guide) 请查看说明。
[注意] 重启前请先保存。
[{\"tool\": \"x\"}]
[\"a\", \"b\"]
[1, 2, 3]
[[1, 2]]";
        let cleaned = clean_text_for_speech(input);
        assert_eq!(
            cleaned,
            "[calm]先说结论。 [very excited]这个结果太棒了！ 文档 请查看说明。 [注意] 重启前请先保存。"
        );
    }

    #[test]
    fn test_clean_text_preserves_unmatched_less_than() {
        let input = "当 x < 5 时返回错误。\n如果 a<b && c>d 也继续朗读。";
        let cleaned = clean_text_for_speech(input);
        assert_eq!(
            cleaned,
            "当 x < 5 时返回错误。 如果 a<b && c>d 也继续朗读。"
        );
    }

    #[test]
    fn test_clean_text_truncates_at_450_chars_and_drops_dangling_cue() {
        let line = "一二三四五".repeat(89); // 445 chars; `[excited]` crosses char 450
        let input = format!("{line}\n[excited] 接下来的内容将被截断。\n后面还有更多行。");
        let cleaned = clean_text_for_speech(&input);
        assert!(cleaned.ends_with("..."));
        assert!(!cleaned.contains("[excited"));
        assert!(!cleaned.contains("[exc"));
        assert!(cleaned.chars().count() <= 453);
    }

    #[test]
    fn test_clean_text_snaps_truncation_to_sentence_boundary() {
        let first = format!("{}。", "测试句子内容".repeat(60)); // 361 chars ending in '。'
        let second = format!("{}。", "后续补充说明".repeat(30)); // pushes total > 450
        let input = format!("{first}{second}");
        let cleaned = clean_text_for_speech(&input);
        assert_eq!(cleaned, first);
        assert!(!cleaned.ends_with("..."));

        // Version numbers like `1.8.0` must not be mistaken for sentence boundaries.
        let no_sentence = format!("版本 v1.8.0 {}", "一二三四五".repeat(95));
        let clipped = clean_text_for_speech(&no_sentence);
        assert!(clipped.ends_with("..."));
        assert!(clipped.chars().count() <= 453);
    }

    #[test]
    fn test_retryable_tts_status_only_retries_5xx() {
        assert!(is_retryable_tts_status(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR
        ));
        assert!(is_retryable_tts_status(reqwest::StatusCode::BAD_GATEWAY));
        assert!(is_retryable_tts_status(
            reqwest::StatusCode::SERVICE_UNAVAILABLE
        ));
        assert!(!is_retryable_tts_status(reqwest::StatusCode::BAD_REQUEST));
        assert!(!is_retryable_tts_status(reqwest::StatusCode::UNAUTHORIZED));
        assert!(!is_retryable_tts_status(
            reqwest::StatusCode::TOO_MANY_REQUESTS
        ));
    }

    #[test]
    fn test_tts_request_serialization_skips_empty_reference() {
        let req = TtsRequest {
            text: "hello",
            format: "opus",
            temperature: 0.8,
            reference_id: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("reference_id"));

        let req_with_ref = TtsRequest {
            text: "hello",
            format: "mp3",
            temperature: 0.8,
            reference_id: Some("voice-id-123"),
        };
        let json_ref = serde_json::to_string(&req_with_ref).unwrap();
        assert!(json_ref.contains("\"reference_id\":\"voice-id-123\""));
    }

    #[test]
    fn test_clean_text_handles_tables_links_and_markdown_styles() {
        let input = "\
## **总结**
这是 **重点**，查看 [文档](https://example.com) &amp; 详情。
| 名称 | 状态 |
|---|---|
| 服务A | 正常 |
---
[calm]一切就绪。";
        let cleaned = clean_text_for_speech(input);
        assert!(cleaned.contains("总结 这是 重点，查看 文档 & 详情。"));
        assert!(cleaned.contains("名称，状态 服务A，正常"));
        assert!(cleaned.contains("[calm]一切就绪。"));
        assert!(!cleaned.contains("https://example.com"));
        assert!(!cleaned.contains("**"));
        assert!(!cleaned.contains("---"));
    }
}
