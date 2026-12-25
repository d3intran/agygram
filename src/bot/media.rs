//! Telegram media ingress/egress: attachment download into the scratch directory and automatic
//! delivery of generated artifacts. Everything here is bounded by the hosted Bot API's limits:
//! files download up to 20 MB, upload up to 50 MB, `sendPhoto` up to 10 MB, captions 1024 chars.

use crate::artifacts;
use crate::text::{self, looks_sensitive, safe_attachment_name};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use teloxide::net::Download;
use teloxide::prelude::*;
use teloxide::types::{ChatAction, ChatId, Document, InputFile, ParseMode};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

static DOWNLOAD_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII cleanup guard for hidden temp download files so cancelling `tokio::select!` mid-download
/// never leaves truncated files in `scratch/` to poison subsequent quoted-reply cache lookups.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = tokio::fs::remove_file(&path).await;
                });
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// Streaming `AsyncWrite` wrapper enforcing a hard byte ceiling during Telegram downloads.
struct BoundedFileWriter {
    inner: tokio::fs::File,
    written: u64,
    max_bytes: u64,
}

impl BoundedFileWriter {
    fn new(inner: tokio::fs::File, max_bytes: u64) -> Self {
        Self {
            inner,
            written: 0,
            max_bytes,
        }
    }
}

impl AsyncWrite for BoundedFileWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.written.saturating_add(buf.len() as u64) > self.max_bytes {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("附件超过 {} MB 下载上限", self.max_bytes / 1_048_576),
            )));
        }
        let res = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &res {
            self.written = self.written.saturating_add(*n as u64);
        }
        res
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub const MAX_DOWNLOAD_BYTES: u64 = 20 * 1024 * 1024;
pub const MAX_UPLOAD_BYTES: u64 = 50 * 1024 * 1024;
pub const MAX_PHOTO_BYTES: u64 = 10 * 1024 * 1024;
const MAX_CAPTION_CHARS: usize = 1024;

/// An inbound attachment normalized across the media kinds Telegram uses.
struct Incoming<'a> {
    file_id: &'a str,
    label: &'static str,
    name_hint: Option<&'a str>,
    fallback_name: &'static str,
    mime_ext_hint: Option<&'static str>,
    size: u32, // Telegram fills an unknown size with u32::MAX, so 4 GiB is "not reported"
    is_image: bool,
}

/// Telegram fills an unknown media size with `u32::MAX` rather than omitting it. Photos and voice
/// notes arrive that way, so the sentinel must not be read as "4 GiB" and rejected outright.
fn over_download_limit(raw_size: u32) -> bool {
    raw_size != u32::MAX && u64::from(raw_size) > MAX_DOWNLOAD_BYTES
}

fn document_image_ext(mime: Option<&str>) -> Option<&'static str> {
    let raw = mime?.trim();
    if raw.eq_ignore_ascii_case("image/png") {
        Some("png")
    } else if raw.eq_ignore_ascii_case("image/jpeg") || raw.eq_ignore_ascii_case("image/jpg") {
        Some("jpg")
    } else if raw.eq_ignore_ascii_case("image/webp") {
        Some("webp")
    } else if raw.eq_ignore_ascii_case("image/bmp") || raw.eq_ignore_ascii_case("image/x-ms-bmp") {
        Some("bmp")
    } else {
        None
    }
}

fn has_image_mime(mime: Option<&str>) -> bool {
    mime.is_some_and(|raw| {
        let trimmed = raw.trim();
        trimmed
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
    })
}

fn has_raster_image_extension(file_name: Option<&str>) -> bool {
    file_name
        .and_then(|name| Path::new(name.trim()).extension())
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("jpg")
                || ext.eq_ignore_ascii_case("jpeg")
                || ext.eq_ignore_ascii_case("png")
                || ext.eq_ignore_ascii_case("webp")
                || ext.eq_ignore_ascii_case("bmp")
        })
}

#[inline]
fn is_image_mime_or_filename(mime: Option<&str>, file_name: Option<&str>) -> bool {
    has_image_mime(mime) || has_raster_image_extension(file_name)
}

#[inline]
fn is_image_document(doc: &Document) -> bool {
    let mime: Option<&str> = doc.mime_type.as_ref().map(AsRef::as_ref);
    is_image_mime_or_filename(mime, doc.file_name.as_deref())
}

fn incoming(msg: &Message) -> Option<Incoming<'_>> {
    if let Some(doc) = msg.document() {
        let mime: Option<&str> = doc.mime_type.as_ref().map(AsRef::as_ref);
        let mime_ext = document_image_ext(mime);
        let fallback_name = match mime_ext {
            Some("png") => "image.png",
            Some("jpg") => "image.jpg",
            Some("webp") => "image.webp",
            Some("bmp") => "image.bmp",
            _ => "attached_file.bin",
        };
        return Some(Incoming {
            file_id: &doc.file.id,
            label: "Document",
            name_hint: doc.file_name.as_deref(),
            fallback_name,
            mime_ext_hint: mime_ext,
            size: doc.file.size,
            is_image: is_image_document(doc),
        });
    }
    if let Some(photos) = msg.photo() {
        let photo = photos.last()?;
        return Some(Incoming {
            file_id: &photo.file.id,
            label: "Image",
            name_hint: None,
            fallback_name: "photo.jpg",
            mime_ext_hint: None,
            size: photo.file.size,
            is_image: true,
        });
    }
    if let Some(voice) = msg.voice() {
        return Some(Incoming {
            file_id: &voice.file.id,
            label: "Voice",
            name_hint: None,
            fallback_name: "voice.ogg",
            mime_ext_hint: None,
            size: voice.file.size,
            is_image: false,
        });
    }
    if let Some(video) = msg.video() {
        return Some(Incoming {
            file_id: &video.file.id,
            label: "Video",
            name_hint: video.file_name.as_deref(),
            fallback_name: "video.mp4",
            mime_ext_hint: None,
            size: video.file.size,
            is_image: false,
        });
    }
    if let Some(audio) = msg.audio() {
        return Some(Incoming {
            file_id: &audio.file.id,
            label: "Audio",
            name_hint: audio.file_name.as_deref(),
            fallback_name: "audio.mp3",
            mime_ext_hint: None,
            size: audio.file.size,
            is_image: false,
        });
    }
    if let Some(animation) = msg.animation() {
        return Some(Incoming {
            file_id: &animation.file.id,
            label: "Animation",
            name_hint: animation.file_name.as_deref(),
            fallback_name: "animation.mp4",
            mime_ext_hint: None,
            size: animation.file.size,
            is_image: false,
        });
    }
    None
}

fn attachment_dest_name(msg_id: i32, att: &Incoming<'_>) -> String {
    let mut name = safe_attachment_name(msg_id, att.name_hint, att.fallback_name);
    if let Some(ext) = att.mime_ext_hint
        && Path::new(&name).extension().is_none()
    {
        name.push('.');
        name.push_str(ext);
    }
    name
}

async fn is_non_empty_file(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

/// Scans `scratch_dir` for an already-downloaded attachment belonging to Telegram `msg_id`
/// (`m<msg_id>-*`), ignoring hidden temp files and empty/partial files.
async fn find_cached_message_attachment(scratch_dir: &Path, msg_id: i32) -> Option<PathBuf> {
    let prefix = format!("m{msg_id}-");
    let mut entries = tokio::fs::read_dir(scratch_dir).await.ok()?;
    let mut best: Option<(String, PathBuf)> = None;

    while let Ok(Some(entry)) = entries.next_entry().await {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        if !is_non_empty_file(&path).await {
            continue;
        }
        if best.as_ref().is_none_or(|(prev, _)| name < prev.as_str()) {
            best = Some((name.to_owned(), path));
        }
    }

    best.map(|(_, path)| path)
}

async fn download_incoming_to_scratch(
    bot: &Bot,
    chat_id: i64,
    msg_id: i32,
    att: &Incoming<'_>,
    scratch_dir: &Path,
    image_max_edge: u32,
) -> Result<PathBuf, String> {
    let name = attachment_dest_name(msg_id, att);
    let dest_path = scratch_dir.join(&name);

    let file_info = match bot.get_file(att.file_id).await {
        Ok(info) => info,
        Err(err) => {
            error!(chat_id, file_id = att.file_id, error = ?err, "get_file failed");
            return Err(format!("{err}"));
        }
    };

    if over_download_limit(file_info.size) {
        let mb = f64::from(file_info.size) / 1_048_576.0;
        warn!(
            chat_id,
            file_id = att.file_id,
            mb,
            "rejecting oversized attachment reported by get_file"
        );
        return Err(format!(
            "文件大小 {mb:.1} MB 超过 Bot API 单次下载上限 20 MB"
        ));
    }

    let tmp_seq = DOWNLOAD_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = scratch_dir.join(format!(".m{msg_id}-{}-{tmp_seq}.tmp", std::process::id()));
    let mut tmp_guard = TempFileGuard::new(tmp_path.clone());

    let raw_file = match tokio::fs::File::create(&tmp_path).await {
        Ok(file) => file,
        Err(err) => {
            error!(chat_id, path = %tmp_path.display(), error = %err, "cannot create temp attachment file");
            return Err(format!("本地写入失败: {err}"));
        }
    };
    let mut file_out = BoundedFileWriter::new(raw_file, MAX_DOWNLOAD_BYTES);

    if let Err(err) = bot.download_file(&file_info.path, &mut file_out).await {
        drop(file_out);
        error!(chat_id, path = %dest_path.display(), error = ?err, "attachment download failed");
        return Err(format!("{err}"));
    }

    if let Err(err) = file_out.flush().await {
        drop(file_out);
        error!(chat_id, path = %tmp_path.display(), error = %err, "failed to flush attachment file");
        return Err(format!("本地写入失败: {err}"));
    }
    drop(file_out);

    if let Err(err) = tokio::fs::rename(&tmp_path, &dest_path).await {
        error!(
            chat_id,
            from = %tmp_path.display(),
            to = %dest_path.display(),
            error = %err,
            "failed to promote downloaded attachment into scratch"
        );
        return Err(format!("本地写入失败: {err}"));
    }
    tmp_guard.disarm();

    let final_path = if att.is_image {
        crate::image_resize::maybe_downscale_image_or_transcode(&dest_path, image_max_edge).await
    } else {
        dest_path
    };

    Ok(final_path)
}

/// Returns `true` if `msg` carries a downloadable media attachment.
#[inline]
#[must_use]
pub(crate) fn has_supported_media(msg: &Message) -> bool {
    incoming(msg).is_some()
}

/// Download the message's attachment into `scratch_dir`, telling the user when it cannot be had.
/// Returning `None` means "no attachment text to inject", never silence.
#[tracing::instrument(skip_all, fields(chat_id = msg.chat.id.0, message_id = msg.id.0))]
pub async fn download_media_attachment(
    bot: &Bot,
    msg: &Message,
    scratch_dir: &Path,
    image_max_edge: u32,
) -> Option<String> {
    let att = incoming(msg)?;
    let chat_id = msg.chat.id.0;

    // u32::MAX means "size not reported" (photos and voice notes), not "4 GiB": skipping the
    // pre-check there lets get_file/download decide, and their failure is surfaced to the user.
    if over_download_limit(att.size) {
        let mb = f64::from(att.size) / 1_048_576.0;
        warn!(
            chat_id,
            label = att.label,
            mb,
            "skipping oversized attachment"
        );
        if let Err(err) = bot
            .send_message(
                msg.chat.id,
                format!(
                    "⚠️ <b>附件过大已跳过</b>\n{att_label}: <code>{mb:.1} MB</code>，超过 Bot API 单次下载上限 20 MB。可把文件直接放到工作目录后用路径引用。",
                    att_label = att.label
                ),
            )
            .parse_mode(ParseMode::Html)
            .await
        {
            warn!(chat_id, error = ?err, "failed to send oversized attachment notice");
        }
        return None;
    }

    let final_path = match download_incoming_to_scratch(
        bot,
        chat_id,
        msg.id.0,
        &att,
        scratch_dir,
        image_max_edge,
    )
    .await
    {
        Ok(path) => path,
        Err(reason) => {
            notify_media_failure(bot, msg, att.label, &reason).await;
            return None;
        }
    };

    info!(chat_id, label = att.label, path = %final_path.display(), "saved attachment");
    Some(format!(
        "[Attached {} File: {}]\n",
        att.label,
        final_path.display()
    ))
}

/// Resolves a quoted/replied Telegram message's media attachment to a local path inside
/// `scratch_dir`.
///
/// Checks `scratch_dir/m<replied.id>-*` first (reusing the cached original or transcoded file
/// with zero network round-trips), and falls back to downloading the replied message's attachment
/// (photo/document/audio/voice/video/animation) into `scratch_dir` and downscaling/transcoding
/// raster images when needed. Never sends user-facing error notices on failure so quoted context
/// resolution stays non-intrusive.
#[allow(dead_code)]
#[tracing::instrument(skip_all, fields(chat_id = replied.chat.id.0, replied_msg_id = replied.id.0))]
pub(crate) async fn resolve_quoted_media_attachment(
    bot: &Bot,
    replied: &Message,
    scratch_dir: &Path,
    image_max_edge: u32,
) -> Option<(&'static str, PathBuf)> {
    let att = incoming(replied)?;
    let chat_id = replied.chat.id.0;
    let replied_id = replied.id.0;

    let expected_path = scratch_dir.join(attachment_dest_name(replied_id, &att));
    if is_non_empty_file(&expected_path).await {
        debug!(
            chat_id,
            replied_id,
            label = att.label,
            path = %expected_path.display(),
            "reused exact cached quoted attachment"
        );
        return Some((att.label, expected_path));
    }

    if let Some(cached) = find_cached_message_attachment(scratch_dir, replied_id).await {
        debug!(
            chat_id,
            replied_id,
            label = att.label,
            path = %cached.display(),
            "reused cached quoted attachment by message id prefix"
        );
        return Some((att.label, cached));
    }

    if over_download_limit(att.size) {
        let mb = f64::from(att.size) / 1_048_576.0;
        warn!(
            chat_id,
            replied_id,
            label = att.label,
            mb,
            "skipping oversized quoted attachment"
        );
        return None;
    }

    match download_incoming_to_scratch(bot, chat_id, replied_id, &att, scratch_dir, image_max_edge)
        .await
    {
        Ok(final_path) => {
            info!(
                chat_id,
                replied_id,
                label = att.label,
                path = %final_path.display(),
                "downloaded quoted attachment"
            );
            Some((att.label, final_path))
        }
        Err(reason) => {
            warn!(
                chat_id,
                replied_id,
                label = att.label,
                reason = %reason,
                "failed to download quoted attachment"
            );
            None
        }
    }
}

async fn notify_media_failure(bot: &Bot, msg: &Message, label: &str, reason: &str) {
    if let Err(err) = bot
        .send_message(
            msg.chat.id,
            format!(
                "⚠️ <b>{label} 附件未能获取</b>\n<code>{reason}</code>\n任务将继续，但模型看不到这个文件。",
                label = text::escape_html(label),
                reason = text::escape_html(reason)
            ),
        )
        .parse_mode(ParseMode::Html)
        .await
    {
        warn!(chat_id = msg.chat.id.0, error = ?err, "failed to notify media download failure");
    }
}

/// Which Telegram method can carry this file, respecting the API ceilings. Images above the
/// `sendPhoto` limit go out as documents rather than failing the upload outright. GIF must use
/// `sendAnimation` (Telegram rejects it as a photo) and sound-bearing containers `sendVideo`
/// (`sendAnimation` is documented as GIF or H.264 *without* sound).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeliveryChannel {
    Animation,
    Video,
    Photo,
    Document,
    Oversize,
    Blocked,
}

impl DeliveryChannel {
    #[inline]
    const fn as_str(self) -> &'static str {
        match self {
            Self::Animation => "animation",
            Self::Video => "video",
            Self::Photo => "photo",
            Self::Document => "document",
            Self::Oversize => "oversize",
            Self::Blocked => "blocked",
        }
    }
}

fn delivery_channel(extension: &str, size: u64) -> DeliveryChannel {
    if extension.is_empty() || artifacts::is_binary_executable_extension(extension) {
        return DeliveryChannel::Blocked;
    }
    let is_photo = matches!(extension, "png" | "jpg" | "jpeg" | "webp");
    let is_animation = extension == "gif";
    let is_video = matches!(extension, "mp4" | "mov" | "m4v" | "webm" | "mkv");
    if is_animation && size <= MAX_UPLOAD_BYTES {
        DeliveryChannel::Animation
    } else if is_video && size <= MAX_UPLOAD_BYTES {
        DeliveryChannel::Video
    } else if is_photo && size <= MAX_PHOTO_BYTES {
        DeliveryChannel::Photo
    } else if size <= MAX_UPLOAD_BYTES {
        DeliveryChannel::Document
    } else {
        DeliveryChannel::Oversize
    }
}

/// HTML-escapes `raw` while guaranteeing the escaped output fits within `max_escaped_chars`
/// characters without slicing an HTML entity (`&amp;`, `&lt;`, etc.) or UTF-8 code point.
fn escape_html_truncated(raw: &str, max_escaped_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_escaped_chars.saturating_mul(2)));
    let mut escaped_chars = 0usize;
    let limit_with_ellipsis = max_escaped_chars.saturating_sub(3);
    let mut checkpoint_byte_len = 0usize;
    let mut truncated = false;

    for c in raw.chars() {
        let entity = match c {
            '&' => Some("&amp;"),
            '<' => Some("&lt;"),
            '>' => Some("&gt;"),
            '"' => Some("&quot;"),
            '\'' => Some("&#39;"),
            _ => None,
        };
        let step_chars = entity.map_or(1, str::len);
        if escaped_chars + step_chars > max_escaped_chars {
            truncated = true;
            break;
        }
        if let Some(ent) = entity {
            out.push_str(ent);
        } else {
            out.push(c);
        }
        escaped_chars += step_chars;
        if escaped_chars <= limit_with_ellipsis {
            checkpoint_byte_len = out.len();
        }
    }

    if truncated {
        out.truncate(checkpoint_byte_len);
        if max_escaped_chars >= 3 {
            out.push_str("...");
        }
    }
    out
}

/// Formats an HTML file caption that strictly obeys Telegram's 1024-character limit after escaping.
#[must_use]
pub(crate) fn format_file_caption(icon: &str, label: &str, file_name: &str) -> String {
    let escaped_label = text::escape_html(label);
    let prefix = format!("{icon} <b>{escaped_label}:</b> <code>");
    let suffix = "</code>";
    let budget = MAX_CAPTION_CHARS.saturating_sub(prefix.chars().count() + suffix.len());
    let shown = escape_html_truncated(file_name, budget);
    format!("{prefix}{shown}{suffix}")
}

#[cfg(test)]
fn caption(text_icon: &str, label: &str, file_name: &str) -> String {
    format_file_caption(text_icon, label, file_name)
}

async fn sleep_retry_after(secs: u32, cancel: &CancellationToken) -> bool {
    let wait = Duration::from_secs(u64::from(secs) + 1);
    tokio::select! {
        biased;
        () = cancel.cancelled() => false,
        () = tokio::time::sleep(wait) => true,
    }
}

/// Delivers explicitly authorized artifact paths resolved by [`artifacts::collect_explicit_deliverables_async`].
#[tracing::instrument(skip_all, fields(chat_id = target_chat.0))]
pub async fn deliver_resolved_artifacts(
    bot: &Bot,
    target_chat: ChatId,
    resolved_paths: &[PathBuf],
    cancel: &CancellationToken,
) {
    let chat_id = target_chat.0;

    for resolved in resolved_paths {
        if cancel.is_cancelled() {
            return;
        }
        let file_name = resolved
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if looks_sensitive(&file_name) || looks_sensitive(&resolved.to_string_lossy()) {
            warn!(chat_id, path = ?resolved, "refusing to auto-deliver sensitive-looking file");
            if let Err(err) = bot
                .send_message(
                    target_chat,
                    format!(
                        "🔒 <b>已阻止发送疑似敏感文件</b>\n<code>{name}</code>\n需要它时请显式使用 <code>/file</code>。",
                        name = text::escape_html(&file_name)
                    ),
                )
                .parse_mode(ParseMode::Html)
                .await
            {
                warn!(chat_id, error = ?err, "failed to send sensitive-file block notice");
            }
            continue;
        }

        let meta = match tokio::fs::metadata(resolved).await {
            Ok(m) => m,
            Err(err) => {
                warn!(chat_id, path = %resolved.display(), error = %err, "failed to stat artifact");
                continue;
            }
        };
        let extension = resolved
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_lowercase)
            .unwrap_or_default();
        let channel = delivery_channel(&extension, meta.len());

        if channel == DeliveryChannel::Blocked {
            warn!(
                chat_id,
                path = %resolved.display(),
                "skipping blocked extensionless/binary artifact"
            );
            continue;
        }

        if channel == DeliveryChannel::Oversize {
            error!(
                chat_id,
                path = %resolved.display(),
                size_mb = meta.len() / 1_048_576,
                "artifact exceeds 50 MB Bot API upload ceiling"
            );
            if let Err(err) = bot
                .send_message(
                    target_chat,
                    format!(
                        "⚠️ <b>产物过大未发送</b>\n<code>{name}</code> 约 <code>{mb:.1} MB</code>，超过 Bot API 的 50 MB 上传上限。可在服务器直接取用该路径。",
                        name = text::escape_html(&file_name),
                        mb = meta.len() as f64 / 1_048_576.0
                    ),
                )
                .parse_mode(ParseMode::Html)
                .await
            {
                warn!(chat_id, error = ?err, "failed to send oversize artifact notice");
            }
            continue;
        }

        let chat_action = match channel {
            DeliveryChannel::Photo => ChatAction::UploadPhoto,
            DeliveryChannel::Video | DeliveryChannel::Animation => ChatAction::UploadVideo,
            DeliveryChannel::Document => ChatAction::UploadDocument,
            DeliveryChannel::Oversize | DeliveryChannel::Blocked => {
                unreachable!("oversize and blocked handled above")
            }
        };
        let action_bot = bot.clone();
        tokio::spawn(async move {
            let _ = action_bot.send_chat_action(target_chat, chat_action).await;
        });

        let mut send_result =
            send_artifact_via_channel(bot, target_chat, channel, resolved, &file_name).await;
        if let Err(teloxide::RequestError::RetryAfter(secs)) = send_result {
            if !sleep_retry_after(secs.seconds(), cancel).await {
                return;
            }
            send_result =
                send_artifact_via_channel(bot, target_chat, channel, resolved, &file_name).await;
        }

        if cancel.is_cancelled() {
            return;
        }

        // If Telegram rejected `sendPhoto` (e.g. extreme aspect ratio or resolution), fall back to
        // `sendDocument` so the image is still delivered cleanly at full resolution.
        if send_result.is_err()
            && channel == DeliveryChannel::Photo
            && meta.len() <= MAX_UPLOAD_BYTES
        {
            warn!(
                chat_id,
                path = %resolved.display(),
                "sendPhoto rejected; retrying artifact upload as document"
            );
            send_result = send_artifact_via_channel(
                bot,
                target_chat,
                DeliveryChannel::Document,
                resolved,
                &file_name,
            )
            .await;
            if let Err(teloxide::RequestError::RetryAfter(secs)) = send_result {
                if !sleep_retry_after(secs.seconds(), cancel).await {
                    return;
                }
                send_result = send_artifact_via_channel(
                    bot,
                    target_chat,
                    DeliveryChannel::Document,
                    resolved,
                    &file_name,
                )
                .await;
            }
        }

        if cancel.is_cancelled() {
            return;
        }

        if let Err(err) = send_result {
            error!(
                chat_id,
                channel = channel.as_str(),
                path = %resolved.display(),
                error = ?err,
                "artifact upload failed"
            );
            if let Err(notice_err) = bot
                .send_message(
                    target_chat,
                    format!(
                        "⚠️ <b>产物发送失败</b>\n<code>{name}</code>: <code>{reason}</code>",
                        name = text::escape_html(&file_name),
                        reason = text::escape_html(&err.to_string())
                    ),
                )
                .parse_mode(ParseMode::Html)
                .await
            {
                warn!(chat_id, error = ?notice_err, "failed to send artifact failure notice");
            }
        }
    }
}

async fn send_artifact_via_channel(
    bot: &Bot,
    target_chat: ChatId,
    channel: DeliveryChannel,
    resolved: &Path,
    file_name: &str,
) -> Result<(), teloxide::RequestError> {
    let input = InputFile::file(resolved);
    match channel {
        DeliveryChannel::Animation => bot
            .send_animation(target_chat, input)
            .caption(format_file_caption("🎬", "Generated Animation", file_name))
            .parse_mode(ParseMode::Html)
            .await
            .map(|_| ()),
        DeliveryChannel::Video => bot
            .send_video(target_chat, input)
            .caption(format_file_caption("🎞️", "Generated Video", file_name))
            .parse_mode(ParseMode::Html)
            .await
            .map(|_| ()),
        DeliveryChannel::Photo => bot
            .send_photo(target_chat, input)
            .caption(format_file_caption("🖼️", "Generated Image", file_name))
            .parse_mode(ParseMode::Html)
            .await
            .map(|_| ()),
        DeliveryChannel::Document => bot
            .send_document(target_chat, input)
            .caption(format_file_caption("📄", "Generated Artifact", file_name))
            .parse_mode(ParseMode::Html)
            .await
            .map(|_| ()),
        DeliveryChannel::Oversize | DeliveryChannel::Blocked => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_names_cannot_escape_the_scratch_directory() {
        for hostile in [
            "../../etc/cron.d/evil",
            "/home/user/.ssh/authorized_keys",
            "..\\..\\windows\\system32\\x",
            "\u{0}.bashrc",
            "….bashrc",
            "a/../../b",
        ] {
            let name = safe_attachment_name(7, Some(hostile), "fallback.bin");
            let path = Path::new(&name);
            assert!(
                path.is_relative() && path.components().count() == 1,
                "not a single safe component: {name}"
            );
            assert_ne!(name.as_str(), "..");
            assert!(!name.starts_with("m7-."), "dot file survived: {name}");
            assert!(name.starts_with("m7-"));
        }
    }

    #[test]
    fn missing_or_empty_names_fall_back() {
        assert_eq!(safe_attachment_name(3, None, "photo.jpg"), "m3-photo.jpg");
        assert_eq!(
            safe_attachment_name(3, Some("   "), "voice.ogg"),
            "m3-voice.ogg"
        );
        assert_eq!(
            safe_attachment_name(3, Some("..."), "video.mp4"),
            "m3-video.mp4"
        );
    }

    #[test]
    fn long_names_are_clipped_without_splitting_glyphs() {
        let name = safe_attachment_name(9, Some(&"中".repeat(120)), "f.bin");
        assert!(
            name.chars().count() <= 9 + 60,
            "not clipped: {}",
            name.len()
        );
        assert!(name.contains('中'), "CJK lost: {name}");
    }

    #[test]
    fn message_id_prefixes_prevent_overwrites() {
        assert_ne!(
            safe_attachment_name(1, Some("a.txt"), "f.bin"),
            safe_attachment_name(2, Some("a.txt"), "f.bin")
        );
    }

    #[test]
    fn unknown_media_size_is_not_read_as_four_gigabytes() {
        assert!(
            !over_download_limit(u32::MAX),
            "unknown size must not be rejected"
        );
        assert!(!over_download_limit(1024));
        assert!(!over_download_limit(MAX_DOWNLOAD_BYTES as u32));
        assert!(over_download_limit(MAX_DOWNLOAD_BYTES as u32 + 1));
    }

    #[test]
    fn channel_choice_respects_telegram_limits() {
        assert_eq!(delivery_channel("png", 1024), DeliveryChannel::Photo);
        assert_eq!(
            delivery_channel("jpg", MAX_PHOTO_BYTES),
            DeliveryChannel::Photo
        );
        assert_eq!(
            delivery_channel("png", MAX_PHOTO_BYTES + 1),
            DeliveryChannel::Document
        );
        assert_eq!(delivery_channel("gif", 4096), DeliveryChannel::Animation);
        assert_eq!(delivery_channel("mp4", 4096), DeliveryChannel::Video);
        assert_eq!(delivery_channel("mkv", 4096), DeliveryChannel::Video);
        assert_eq!(
            delivery_channel("mov", MAX_UPLOAD_BYTES),
            DeliveryChannel::Video
        );
        assert_eq!(
            delivery_channel("mp4", MAX_UPLOAD_BYTES + 1),
            DeliveryChannel::Oversize
        );
        assert_eq!(
            delivery_channel("pdf", MAX_UPLOAD_BYTES),
            DeliveryChannel::Document
        );
        assert_eq!(
            delivery_channel("zip", MAX_UPLOAD_BYTES + 1),
            DeliveryChannel::Oversize
        );
        assert_eq!(
            delivery_channel("tar", MAX_UPLOAD_BYTES + 1),
            DeliveryChannel::Oversize
        );
        assert_eq!(
            delivery_channel("bin", MAX_DOWNLOAD_BYTES * 4),
            DeliveryChannel::Blocked
        );
        assert_eq!(delivery_channel("", 1024), DeliveryChannel::Blocked);
        assert_eq!(delivery_channel("exe", 1024), DeliveryChannel::Blocked);
        assert_eq!(delivery_channel("so", 1024), DeliveryChannel::Blocked);
        assert_eq!(delivery_channel("md", 1024), DeliveryChannel::Document);
        assert_eq!(delivery_channel("txt", 1024), DeliveryChannel::Document);
        assert_eq!(delivery_channel("html", 1024), DeliveryChannel::Document);
        assert_eq!(delivery_channel("rs", 1024), DeliveryChannel::Document);
        assert_eq!(delivery_channel("toml", 1024), DeliveryChannel::Document);
    }

    #[test]
    fn workspace_files_and_blocked_code_are_not_auto_delivered() {
        let cargo_toml = Path::new("/home/azureuser/agygram-src/Cargo.toml");
        let agygram_bin = Path::new("/home/azureuser/agygram");
        let update_script = Path::new("/home/azureuser/update-agygram.sh");
        let report_pdf = Path::new("/home/azureuser/report.pdf");
        let plot_png = Path::new("/home/azureuser/plot.png");

        // Legacy workspace-scan policy remains unchanged under `is_deliverable_artifact_path`.
        assert!(!artifacts::is_deliverable_artifact_path(cargo_toml, false));
        assert!(!artifacts::is_deliverable_artifact_path(agygram_bin, false));
        assert!(!artifacts::is_deliverable_artifact_path(
            update_script,
            false
        ));
        assert_eq!(delivery_channel("", 1024), DeliveryChannel::Blocked);
        assert_eq!(delivery_channel("elf", 1024), DeliveryChannel::Blocked);

        // Explicit document/media routing supports pdf/md/png cleanly via Telegram Bot API.
        assert!(artifacts::is_deliverable_artifact_path(report_pdf, false));
        assert!(artifacts::is_deliverable_artifact_path(plot_png, false));
        assert_eq!(delivery_channel("pdf", 1024), DeliveryChannel::Document);
        assert_eq!(delivery_channel("md", 1024), DeliveryChannel::Document);
        assert_eq!(delivery_channel("png", 1024), DeliveryChannel::Photo);

        // Inside scratch_dir:
        let scratch_cargo = Path::new("/home/azureuser/scratch/Cargo.toml");
        let scratch_bin = Path::new("/home/azureuser/scratch/agygram");
        let scratch_script = Path::new("/home/azureuser/scratch/update-agygram.sh");
        assert!(!artifacts::is_deliverable_artifact_path(
            scratch_cargo,
            true
        ));
        assert!(!artifacts::is_deliverable_artifact_path(scratch_bin, true));
        assert!(!artifacts::is_deliverable_artifact_path(
            scratch_script,
            true
        ));

        let scratch_pdf = Path::new("/home/azureuser/scratch/report.pdf");
        let scratch_png = Path::new("/home/azureuser/scratch/plot.png");
        assert!(artifacts::is_deliverable_artifact_path(scratch_pdf, true));
        assert!(artifacts::is_deliverable_artifact_path(scratch_png, true));
    }

    #[test]
    fn sensitive_names_are_blocked() {
        for name in [
            ".env",
            ".gitconfig",
            "id_rsa",
            "server.pem",
            "tls.key",
            "gcp-credentials.json",
            "app_secrets.yaml",
            "api_key.txt",
            "netrc",
        ] {
            assert!(looks_sensitive(name), "{name} should be blocked");
        }
        for name in [
            "chart.png",
            "report.pdf",
            "data.csv",
            "main.rs",
            "index.html",
        ] {
            assert!(!looks_sensitive(name), "{name} should be allowed");
        }
    }

    #[test]
    fn captions_stay_under_the_telegram_limit_and_escape_html() {
        let long_name = format!("{}.png", "x".repeat(4000));
        let html = caption("🖼️", "Generated Image", &long_name);
        assert!(
            html.chars().count() <= MAX_CAPTION_CHARS,
            "caption exceeded 1024 chars: {}",
            html.chars().count()
        );
        assert!(html.contains("..."), "expected an ellipsis marker");

        let special_name = "report <v1> & \"final\" 'ok'.png";
        let escaped = caption("📄", "Generated Artifact", special_name);
        assert!(escaped.contains("report &lt;v1&gt; &amp; &quot;final&quot; &#39;ok&#39;.png"));

        let dense_entities = "<&>".repeat(500);
        let dense_caption = caption("📄", "Generated Artifact", &dense_entities);
        assert!(
            dense_caption.chars().count() <= MAX_CAPTION_CHARS,
            "escaped caption exceeded 1024 chars: {}",
            dense_caption.chars().count()
        );
        assert!(dense_caption.ends_with("...</code>"));
        assert!(!dense_caption.ends_with("&...</code>"));
        assert!(!dense_caption.ends_with("&l...</code>"));
        assert!(!dense_caption.ends_with("&lt...</code>"));
    }

    #[test]
    fn image_documents_are_detected_by_mime_or_raster_extension() {
        assert!(is_image_mime_or_filename(Some("image/png"), None));
        assert!(is_image_mime_or_filename(Some("IMAGE/JPEG"), Some("shot")));
        assert!(is_image_mime_or_filename(
            Some("application/octet-stream"),
            Some("screen.PNG")
        ));
        assert!(is_image_mime_or_filename(None, Some("photo.jpeg")));
        assert!(is_image_mime_or_filename(None, Some("clip.webp")));
        assert!(is_image_mime_or_filename(None, Some("raw.bmp")));
        assert!(!is_image_mime_or_filename(
            Some("application/pdf"),
            Some("report.pdf")
        ));
        assert!(!is_image_mime_or_filename(
            Some("text/plain"),
            Some("notes.txt")
        ));
        assert!(!is_image_mime_or_filename(None, Some("archive.tar.gz")));

        let png_doc_msg: Message = serde_json::from_str(
            r#"{
                "message_id": 55,
                "date": 1700000000,
                "chat": { "id": 100, "type": "private" },
                "document": {
                    "file_id": "doc-png",
                    "file_unique_id": "u-png",
                    "file_name": "screenshot",
                    "mime_type": "image/png",
                    "file_size": 2048
                }
            }"#,
        )
        .unwrap();
        let inc = incoming(&png_doc_msg).expect("document incoming");
        assert_eq!(inc.label, "Document");
        assert!(inc.is_image);
        assert_eq!(attachment_dest_name(55, &inc), "m55-screenshot.png");

        let pdf_doc_msg: Message = serde_json::from_str(
            r#"{
                "message_id": 56,
                "date": 1700000000,
                "chat": { "id": 100, "type": "private" },
                "document": {
                    "file_id": "doc-pdf",
                    "file_unique_id": "u-pdf",
                    "file_name": "report.pdf",
                    "mime_type": "application/pdf",
                    "file_size": 2048
                }
            }"#,
        )
        .unwrap();
        let pdf_inc = incoming(&pdf_doc_msg).expect("pdf incoming");
        assert!(!pdf_inc.is_image);
        assert_eq!(attachment_dest_name(56, &pdf_inc), "m56-report.pdf");
    }

    #[tokio::test]
    async fn resolve_quoted_media_reuses_cached_and_transcoded_scratch_files() {
        let dir = std::env::temp_dir().join(format!(
            "agygram_tg_media_quote_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();

        // Write a non-empty transcoded JPEG for message 42 (originally sent as screenshot.png),
        // an unrelated message 420 file, a hidden temp file, and an empty file for message 43.
        let transcoded = dir.join("m42-screenshot.jpg");
        tokio::fs::write(&transcoded, b"jpeg-bytes").await.unwrap();
        tokio::fs::write(dir.join("m420-other.jpg"), b"other-bytes")
            .await
            .unwrap();
        tokio::fs::write(dir.join(".m42-screenshot.resize-1.jpg"), b"tmp")
            .await
            .unwrap();
        tokio::fs::write(dir.join("m43-empty.jpg"), b"")
            .await
            .unwrap();

        assert_eq!(
            find_cached_message_attachment(&dir, 42).await,
            Some(transcoded.clone())
        );
        assert_eq!(find_cached_message_attachment(&dir, 43).await, None);
        assert_eq!(find_cached_message_attachment(&dir, 999).await, None);

        let replied_doc: Message = serde_json::from_str(
            r#"{
                "message_id": 42,
                "date": 1700000000,
                "chat": { "id": 100, "type": "private" },
                "document": {
                    "file_id": "doc-42",
                    "file_unique_id": "u-42",
                    "file_name": "screenshot.png",
                    "mime_type": "image/png",
                    "file_size": 4096
                }
            }"#,
        )
        .unwrap();
        let bot = Bot::new("123456:TEST_TOKEN");
        let resolved = resolve_quoted_media_attachment(&bot, &replied_doc, &dir, 1280).await;
        assert_eq!(resolved, Some(("Document", transcoded)));

        let text_only: Message = serde_json::from_str(
            r#"{
                "message_id": 44,
                "date": 1700000000,
                "chat": { "id": 100, "type": "private" },
                "text": "no attachment"
            }"#,
        )
        .unwrap();
        assert_eq!(
            resolve_quoted_media_attachment(&bot, &text_only, &dir, 1280).await,
            None
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
