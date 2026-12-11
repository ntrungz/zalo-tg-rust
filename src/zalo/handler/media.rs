use crate::config;
use crate::telegram::api::{tg, InputFile, MediaGroupInputItem, TgError};
use crate::telegram::types::{ForumTopic, Message};
use crate::util::tg_queue::tg_queue;
use crate::zalo::login_app::render_qr_png;
use anyhow::Result;
use percent_encoding::percent_decode_str;
use regex::Regex;
use serde_json::{json, Value};
use std::future::Future;
use std::path::Path;
use std::sync::LazyLock;
use url::Url;

static LOCAL_FILE_ERR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(file://|http url|url host|wrong file|failed to get.*url|file.*not found|can't open|unsupported.*protocol)",
    )
    .unwrap()
});

static BANK_PTAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<p[^>]*>([^<]+)</p>").unwrap());
static BANK_CONTENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"content=([^&"< ]+)"#).unwrap());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BankCardInfo {
    pub bank_name: String,
    pub account_number: String,
    pub holder_name: Option<String>,
    pub vietqr: String,
}

pub fn parse_bank_card_html(html: &str) -> Option<BankCardInfo> {
    let ptags: Vec<String> = BANK_PTAG_RE
        .captures_iter(html)
        .filter_map(|cap| {
            let t = cap.get(1)?.as_str().trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        })
        .collect();

    let normalised = html.replace("&amp;", "&");
    let content_raw = BANK_CONTENT_RE.captures(&normalised)?.get(1)?.as_str();
    let vietqr = percent_decode_str(content_raw)
        .decode_utf8()
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| content_raw.to_string());
    if vietqr.is_empty() {
        return None;
    }

    let numeric_tags: Vec<&String> = ptags
        .iter()
        .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    let text_tags: Vec<&String> = ptags
        .iter()
        .filter(|t| t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()))
        .collect();

    let account_number = numeric_tags
        .iter()
        .find(|t| t.len() != 6)
        .or_else(|| numeric_tags.get(1))
        .or_else(|| numeric_tags.first())
        .map(|s| (*s).clone())
        .unwrap_or_default();
    let bank_name = text_tags.first().map(|s| (*s).clone()).unwrap_or_default();
    let holder_name = text_tags
        .get(1)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Some(BankCardInfo {
        bank_name,
        account_number,
        holder_name,
        vietqr,
    })
}

pub fn generate_vietqr_png(vietqr: &str) -> Result<Vec<u8>> {
    render_qr_png(vietqr, 300)
}

pub fn telegram_error_code(err: &anyhow::Error) -> Option<i64> {
    if let Some(e) = err.downcast_ref::<TgError>() {
        return e.code;
    }
    let msg = err.to_string();
    if msg.contains("Telegram API error 400:") {
        return Some(400);
    }
    None
}

pub fn telegram_error_description(err: &anyhow::Error) -> String {
    if let Some(e) = err.downcast_ref::<TgError>() {
        return e.description.clone();
    }
    err.to_string()
}

pub fn is_download_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(req_err) = cause.downcast_ref::<reqwest::Error>() {
            if req_err.is_timeout() || req_err.is_connect() || req_err.is_request() {
                return true;
            }
        }
        let msg = cause.to_string();
        if [
            "ETIMEDOUT",
            "ECONNRESET",
            "ENOTFOUND",
            "ECONNREFUSED",
            "ECONNABORTED",
            "Failed to download media",
            "timed out",
        ]
        .iter()
        .any(|needle| msg.contains(needle))
        {
            return true;
        }
    }
    false
}

/// Prefer zero-copy `file://` URIs when running against a local Bot API server (`--local`).
pub fn telegram_media_file(file_path: &Path, force_multipart: bool) -> InputFile {
    if config::get().telegram.local_server.is_some() && !force_multipart {
        let abs = if file_path.is_absolute() {
            file_path.to_path_buf()
        } else {
            std::fs::canonicalize(file_path).unwrap_or_else(|_| file_path.to_path_buf())
        };
        if let Ok(url) = Url::from_file_path(&abs) {
            return InputFile::LocalUri(url.to_string());
        }
    }
    InputFile::Path(file_path.to_path_buf())
}

pub async fn telegram_media_file_with_name(
    file_path: &Path,
    file_name: &str,
    force_multipart: bool,
) -> InputFile {
    if config::get().telegram.local_server.is_some() && !force_multipart {
        return telegram_media_file(file_path, false);
    }
    match tokio::fs::read(file_path).await {
        Ok(data) => InputFile::Bytes {
            name: file_name.to_string(),
            data,
        },
        Err(_) => InputFile::Path(file_path.to_path_buf()),
    }
}

/// Retry a local-URI rejection (HTTP 400 from local Bot API server) as multipart.
pub async fn with_local_media_fallback<T, F, Fut>(operation: F, label: &str) -> Result<T>
where
    F: Fn(bool) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    match operation(false).await {
        Ok(v) => Ok(v),
        Err(err) => {
            let desc = telegram_error_description(&err);
            let is_local_err =
                telegram_error_code(&err) == Some(400) && LOCAL_FILE_ERR_RE.is_match(&desc);
            if config::get().telegram.local_server.is_none() || !is_local_err {
                return Err(err);
            }
            eprintln!("[Zalo→TG] {label}: local URI rejected ({desc}); retrying multipart");
            operation(true).await
        }
    }
}

pub async fn send_animation_with_fallback(
    local_path: &Path,
    options: &Value,
    file_name: &str,
) -> Result<Message> {
    let group_id = config::get().telegram.group_id;
    match with_local_media_fallback(
        |force_multipart| {
            let extra = options.clone();
            async move {
                let file = telegram_media_file(local_path, force_multipart);
                tg_send_animation(group_id, file, extra).await
            }
        },
        "Animation upload",
    )
    .await
    {
        Ok(m) => return Ok(m),
        Err(err) => eprintln!("[Zalo→TG] Animation rejected; trying video: {err}"),
    }

    match with_local_media_fallback(
        |force_multipart| {
            let extra = options.clone();
            async move {
                let file = telegram_media_file(local_path, force_multipart);
                tg_send_video(group_id, file, extra).await
            }
        },
        "Animation video fallback",
    )
    .await
    {
        Ok(m) => return Ok(m),
        Err(err) => eprintln!("[Zalo→TG] Animation video rejected; sending as document: {err}"),
    }

    with_local_media_fallback(
        |force_multipart| {
            let extra = options.clone();
            let fname = file_name.to_string();
            async move {
                let file = if force_multipart {
                    telegram_media_file_with_name(local_path, &fname, true).await
                } else {
                    telegram_media_file(local_path, false)
                };
                tg_send_document(group_id, file, extra).await
            }
        },
        "Animation document fallback",
    )
    .await
}

// ── Rate-limited Telegram helpers (routed through tg_queue) ───────────────────

pub async fn tg_send_message(chat_id: i64, text: &str, extra: Value) -> Result<Message> {
    tg_queue(|| {
        let text = text.to_string();
        let extra = extra.clone();
        async move { tg().send_message(chat_id, &text, extra).await }
    })
    .await
}

pub async fn tg_send_photo(chat_id: i64, photo: InputFile, extra: Value) -> Result<Message> {
    tg_queue(|| {
        let photo = photo.clone();
        let extra = extra.clone();
        async move { tg().send_photo(chat_id, photo, extra).await }
    })
    .await
}

pub async fn tg_send_video(chat_id: i64, video: InputFile, extra: Value) -> Result<Message> {
    tg_queue(|| {
        let video = video.clone();
        let extra = extra.clone();
        async move { tg().send_video(chat_id, video, extra).await }
    })
    .await
}

pub async fn tg_send_document(chat_id: i64, doc: InputFile, extra: Value) -> Result<Message> {
    tg_queue(|| {
        let doc = doc.clone();
        let extra = extra.clone();
        async move { tg().send_document(chat_id, doc, extra).await }
    })
    .await
}

pub async fn tg_send_voice(chat_id: i64, voice: InputFile, extra: Value) -> Result<Message> {
    tg_queue(|| {
        let voice = voice.clone();
        let extra = extra.clone();
        async move { tg().send_voice(chat_id, voice, extra).await }
    })
    .await
}

pub async fn tg_send_animation(
    chat_id: i64,
    animation: InputFile,
    extra: Value,
) -> Result<Message> {
    tg_queue(|| {
        let animation = animation.clone();
        let extra = extra.clone();
        async move { tg().send_animation(chat_id, animation, extra).await }
    })
    .await
}

pub async fn tg_send_sticker(chat_id: i64, sticker: InputFile, extra: Value) -> Result<Message> {
    tg_queue(|| {
        let sticker = sticker.clone();
        let extra = extra.clone();
        async move { tg().send_sticker(chat_id, sticker, extra).await }
    })
    .await
}

pub async fn tg_send_location(chat_id: i64, lat: f64, lng: f64, extra: Value) -> Result<Message> {
    tg_queue(|| {
        let extra = extra.clone();
        async move { tg().send_location(chat_id, lat, lng, extra).await }
    })
    .await
}

pub async fn tg_send_media_group(
    chat_id: i64,
    media: Vec<MediaGroupInputItem>,
    extra: Value,
) -> Result<Vec<Message>> {
    tg_queue(|| {
        let media = media.clone();
        let extra = extra.clone();
        async move { tg().send_media_group(chat_id, media, extra).await }
    })
    .await
}

pub async fn tg_send_poll(
    chat_id: i64,
    question: &str,
    options: Vec<String>,
    extra: Value,
) -> Result<Message> {
    tg_queue(|| {
        let question = question.to_string();
        let options = options.clone();
        let extra = extra.clone();
        async move { tg().send_poll(chat_id, &question, options, extra).await }
    })
    .await
}

pub async fn tg_edit_message_text(
    chat_id: i64,
    message_id: i64,
    text: &str,
    extra: Value,
) -> Result<Value> {
    tg_queue(|| {
        let text = text.to_string();
        let extra = extra.clone();
        async move {
            tg().edit_message_text(chat_id, message_id, &text, extra)
                .await
        }
    })
    .await
}

pub async fn tg_edit_forum_topic(chat_id: i64, topic_id: i64, name: &str) -> Result<bool> {
    tg_queue(|| {
        let name = name.to_string();
        async move { tg().edit_forum_topic(chat_id, topic_id, &name).await }
    })
    .await
}

pub async fn tg_create_forum_topic_with_color(
    chat_id: i64,
    name: &str,
    icon_color: i64,
) -> Result<ForumTopic> {
    tg_queue(|| {
        let name = name.to_string();
        async move {
            tg().call::<ForumTopic>(
                "createForumTopic",
                json!({
                    "chat_id": chat_id,
                    "name": name,
                    "icon_color": icon_color,
                }),
            )
            .await
        }
    })
    .await
}

pub async fn tg_pin_chat_message(
    chat_id: i64,
    message_id: i64,
    disable_notification: bool,
) -> Result<bool> {
    tg_queue(|| async move {
        tg().pin_chat_message(chat_id, message_id, disable_notification)
            .await
    })
    .await
}

pub async fn tg_set_message_reaction(chat_id: i64, message_id: i64, emoji: &str) -> Result<bool> {
    let reaction = json!([{ "type": "emoji", "emoji": emoji }]);
    tg_queue(|| {
        let reaction = reaction.clone();
        async move {
            tg().set_message_reaction(chat_id, message_id, reaction, false)
                .await
        }
    })
    .await
}

pub async fn tg_send_chat_action(chat_id: i64, topic_id: i64, action: &str) -> Result<bool> {
    tg_queue(|| {
        let action = action.to_string();
        async move {
            tg().call::<bool>(
                "sendChatAction",
                json!({
                    "chat_id": chat_id,
                    "message_thread_id": topic_id,
                    "action": action,
                }),
            )
            .await
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bank_card_html_with_bin_bank_account_holder() {
        let html = r#"
            <div>
              <p>970436</p>
              <p>Vietcombank</p>
              <p>0123456789</p>
              <p>NGUYEN VAN A</p>
              <img src="https://example.com/qr?content=0002010102113857&amp;size=300" />
            </div>
        "#;
        let info = parse_bank_card_html(html).expect("should parse bank card");
        assert_eq!(info.bank_name, "Vietcombank");
        assert_eq!(info.account_number, "0123456789");
        assert_eq!(info.holder_name.as_deref(), Some("NGUYEN VAN A"));
        assert_eq!(info.vietqr, "0002010102113857");
    }

    #[test]
    fn parses_bank_card_html_with_percent_encoded_vietqr_and_no_holder() {
        let html = r#"<p>970407</p><p>Techcombank</p><p>1903333444</p><a href="https://qr?foo=1&amp;content=abc%20123%3Dxyz&amp;bar=2"></a>"#;
        let info = parse_bank_card_html(html).expect("should parse");
        assert_eq!(info.bank_name, "Techcombank");
        assert_eq!(info.account_number, "1903333444");
        assert_eq!(info.holder_name, None);
        assert_eq!(info.vietqr, "abc 123=xyz");
    }

    #[test]
    fn parses_bank_card_html_returns_none_without_content_param() {
        let html = r#"<p>970436</p><p>Vietcombank</p>"#;
        assert!(parse_bank_card_html(html).is_none());
    }

    #[test]
    fn generates_valid_vietqr_png() {
        let png = generate_vietqr_png("000201010211").unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}
