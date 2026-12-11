use crate::telegram::types::*;
use anyhow::{Context, Result};
use reqwest::multipart::{Form, Part};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

static TG_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
        .timeout(Duration::from_secs(90))
        .build()
        .expect("failed to build Telegram HTTP client")
});

#[derive(Debug, Clone)]
pub struct TgError {
    pub code: Option<i64>,
    pub description: String,
    pub retry_after: Option<u64>,
}

impl fmt::Display for TgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(c) = self.code {
            write!(f, "Telegram API error {c}: {}", self.description)
        } else {
            write!(f, "Telegram API error: {}", self.description)
        }
    }
}

impl std::error::Error for TgError {}

#[derive(Debug, Clone)]
pub enum InputFile {
    Path(PathBuf),
    Bytes { name: String, data: Vec<u8> },
    Url(String),
    FileId(String),
    LocalUri(String),
}

#[derive(Debug, Clone)]
pub enum MediaGroupInputItem {
    Photo {
        media: InputFile,
        caption: Option<String>,
        parse_mode: Option<String>,
    },
    Video {
        media: InputFile,
        caption: Option<String>,
        parse_mode: Option<String>,
    },
}

#[derive(Deserialize)]
struct TgResponseParams {
    retry_after: Option<u64>,
}

#[derive(Deserialize)]
struct TgResponse<T> {
    ok: bool,
    result: Option<T>,
    error_code: Option<i64>,
    description: Option<String>,
    parameters: Option<TgResponseParams>,
}

pub struct TgApi;

pub fn tg() -> &'static TgApi {
    &TgApi
}

fn base_url() -> String {
    let cfg = crate::config::get();
    let root = cfg
        .telegram
        .local_server
        .as_deref()
        .unwrap_or("https://api.telegram.org");
    format!("{}/bot{}", root, cfg.telegram.token)
}

fn merge_extra(mut base: Value, extra: Value) -> Value {
    if let (Some(base_obj), Some(extra_obj)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in extra_obj {
            if !v.is_null() {
                base_obj.insert(k.clone(), v.clone());
            }
        }
    }
    base
}

fn add_extra_to_form(mut form: Form, extra: &Value) -> Form {
    if let Some(obj) = extra.as_object() {
        for (k, v) in obj {
            match v {
                Value::Null => {}
                Value::String(s) => {
                    form = form.text(k.clone(), s.clone());
                }
                other => {
                    form = form.text(k.clone(), other.to_string());
                }
            }
        }
    }
    form
}

async fn input_file_to_part(path: &Path) -> Result<Part> {
    let bytes = tokio::fs::read(path)
        .await
        .with_context(|| format!("failed to read upload file {}", path.display()))?;
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file.bin")
        .to_string();
    let mime = mime_guess::from_path(path)
        .first_or_octet_stream()
        .essence_str()
        .to_string();
    Part::bytes(bytes)
        .file_name(fname)
        .mime_str(&mime)
        .map_err(Into::into)
}

async fn parse_tg_response<T: DeserializeOwned>(resp: reqwest::Response) -> Result<T> {
    let status = resp.status();
    let body = resp.bytes().await?;
    let parsed: TgResponse<T> = serde_json::from_slice(&body).with_context(|| {
        format!(
            "Invalid Telegram JSON response (HTTP {}): {}",
            status.as_u16(),
            String::from_utf8_lossy(&body)
        )
    })?;
    if parsed.ok {
        if let Some(result) = parsed.result {
            return Ok(result);
        }
    }
    Err(anyhow::Error::new(TgError {
        code: parsed.error_code.or(Some(status.as_u16() as i64)),
        description: parsed
            .description
            .unwrap_or_else(|| format!("HTTP {}", status.as_u16())),
        retry_after: parsed.parameters.and_then(|p| p.retry_after),
    }))
}

impl TgApi {
    pub async fn call<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T> {
        let url = format!("{}/{method}", base_url());
        let resp = TG_CLIENT.post(&url).json(&params).send().await?;
        parse_tg_response(resp).await
    }

    async fn call_multipart<T: DeserializeOwned>(&self, method: &str, form: Form) -> Result<T> {
        let url = format!("{}/{method}", base_url());
        let resp = TG_CLIENT.post(&url).multipart(form).send().await?;
        parse_tg_response(resp).await
    }

    async fn send_media_field(
        &self,
        method: &str,
        field: &str,
        chat_id: i64,
        file: InputFile,
        extra: Value,
    ) -> Result<Message> {
        match file {
            InputFile::Url(s) | InputFile::FileId(s) | InputFile::LocalUri(s) => {
                let mut base = json!({ "chat_id": chat_id });
                base[field] = Value::String(s);
                self.call(method, merge_extra(base, extra)).await
            }
            InputFile::Path(path) => {
                let part = input_file_to_part(&path).await?;
                let form = Form::new()
                    .text("chat_id", chat_id.to_string())
                    .part(field.to_string(), part);
                let form = add_extra_to_form(form, &extra);
                self.call_multipart(method, form).await
            }
            InputFile::Bytes { name, data } => {
                let mime = mime_guess::from_path(&name)
                    .first_or_octet_stream()
                    .essence_str()
                    .to_string();
                let part = Part::bytes(data).file_name(name).mime_str(&mime)?;
                let form = Form::new()
                    .text("chat_id", chat_id.to_string())
                    .part(field.to_string(), part);
                let form = add_extra_to_form(form, &extra);
                self.call_multipart(method, form).await
            }
        }
    }

    pub async fn get_me(&self) -> Result<User> {
        self.call("getMe", json!({})).await
    }

    pub async fn get_updates(
        &self,
        offset: i64,
        timeout: u64,
        allowed_updates: &[&str],
    ) -> Result<Vec<Update>> {
        self.call(
            "getUpdates",
            json!({
                "offset": offset,
                "timeout": timeout,
                "allowed_updates": allowed_updates,
            }),
        )
        .await
    }

    pub async fn get_file(&self, file_id: &str) -> Result<TgFile> {
        self.call("getFile", json!({ "file_id": file_id })).await
    }

    pub async fn get_file_link(&self, file_id: &str) -> Result<String> {
        let cfg = crate::config::get();
        let file = self.get_file(file_id).await?;
        let file_path = file
            .file_path
            .ok_or_else(|| anyhow::anyhow!("Telegram getFile returned no file_path"))?;

        if let Some(local_server) = &cfg.telegram.local_server {
            if file_path.starts_with('/') {
                let url = url::Url::from_file_path(&file_path)
                    .map_err(|_| anyhow::anyhow!("Invalid local Bot API file path: {file_path}"))?;
                return Ok(url.to_string());
            }
            return Ok(format!(
                "{}/file/bot{}/{}",
                local_server,
                cfg.telegram.token,
                file_path.trim_start_matches('/')
            ));
        }

        Ok(format!(
            "https://api.telegram.org/file/bot{}/{}",
            cfg.telegram.token,
            file_path.trim_start_matches('/')
        ))
    }

    pub async fn send_message(&self, chat_id: i64, text: &str, extra: Value) -> Result<Message> {
        let base = json!({ "chat_id": chat_id, "text": text });
        self.call("sendMessage", merge_extra(base, extra)).await
    }

    pub async fn send_photo(
        &self,
        chat_id: i64,
        photo: InputFile,
        extra: Value,
    ) -> Result<Message> {
        self.send_media_field("sendPhoto", "photo", chat_id, photo, extra)
            .await
    }

    pub async fn send_video(
        &self,
        chat_id: i64,
        video: InputFile,
        extra: Value,
    ) -> Result<Message> {
        self.send_media_field("sendVideo", "video", chat_id, video, extra)
            .await
    }

    pub async fn send_document(
        &self,
        chat_id: i64,
        document: InputFile,
        extra: Value,
    ) -> Result<Message> {
        self.send_media_field("sendDocument", "document", chat_id, document, extra)
            .await
    }

    pub async fn send_voice(
        &self,
        chat_id: i64,
        voice: InputFile,
        extra: Value,
    ) -> Result<Message> {
        self.send_media_field("sendVoice", "voice", chat_id, voice, extra)
            .await
    }

    pub async fn send_animation(
        &self,
        chat_id: i64,
        animation: InputFile,
        extra: Value,
    ) -> Result<Message> {
        self.send_media_field("sendAnimation", "animation", chat_id, animation, extra)
            .await
    }

    pub async fn send_sticker(
        &self,
        chat_id: i64,
        sticker: InputFile,
        extra: Value,
    ) -> Result<Message> {
        self.send_media_field("sendSticker", "sticker", chat_id, sticker, extra)
            .await
    }

    pub async fn send_location(
        &self,
        chat_id: i64,
        latitude: f64,
        longitude: f64,
        extra: Value,
    ) -> Result<Message> {
        let base = json!({
            "chat_id": chat_id,
            "latitude": latitude,
            "longitude": longitude,
        });
        self.call("sendLocation", merge_extra(base, extra)).await
    }

    pub async fn send_contact(
        &self,
        chat_id: i64,
        phone_number: &str,
        first_name: &str,
        extra: Value,
    ) -> Result<Message> {
        let base = json!({
            "chat_id": chat_id,
            "phone_number": phone_number,
            "first_name": first_name,
        });
        self.call("sendContact", merge_extra(base, extra)).await
    }

    pub async fn send_media_group(
        &self,
        chat_id: i64,
        media: Vec<MediaGroupInputItem>,
        extra: Value,
    ) -> Result<Vec<Message>> {
        let needs_multipart = media.iter().any(|item| {
            let file = match item {
                MediaGroupInputItem::Photo { media, .. } => media,
                MediaGroupInputItem::Video { media, .. } => media,
            };
            matches!(file, InputFile::Path(_) | InputFile::Bytes { .. })
        });

        if !needs_multipart {
            let mut items = Vec::with_capacity(media.len());
            for item in media {
                let (kind, file, caption, parse_mode) = match item {
                    MediaGroupInputItem::Photo {
                        media,
                        caption,
                        parse_mode,
                    } => ("photo", media, caption, parse_mode),
                    MediaGroupInputItem::Video {
                        media,
                        caption,
                        parse_mode,
                    } => ("video", media, caption, parse_mode),
                };
                let media_str = match file {
                    InputFile::Url(s) | InputFile::FileId(s) | InputFile::LocalUri(s) => s,
                    _ => unreachable!(),
                };
                let mut obj = json!({ "type": kind, "media": media_str });
                if let Some(c) = caption {
                    obj["caption"] = Value::String(c);
                }
                if let Some(pm) = parse_mode {
                    obj["parse_mode"] = Value::String(pm);
                }
                items.push(obj);
            }
            let base = json!({ "chat_id": chat_id, "media": items });
            return self.call("sendMediaGroup", merge_extra(base, extra)).await;
        }

        let mut form = Form::new().text("chat_id", chat_id.to_string());
        let mut items = Vec::with_capacity(media.len());

        for (i, item) in media.into_iter().enumerate() {
            let (kind, file, caption, parse_mode) = match item {
                MediaGroupInputItem::Photo {
                    media,
                    caption,
                    parse_mode,
                } => ("photo", media, caption, parse_mode),
                MediaGroupInputItem::Video {
                    media,
                    caption,
                    parse_mode,
                } => ("video", media, caption, parse_mode),
            };
            let media_str = match file {
                InputFile::Url(s) | InputFile::FileId(s) | InputFile::LocalUri(s) => s,
                InputFile::Path(path) => {
                    let attach_key = format!("file{i}");
                    let part = input_file_to_part(&path).await?;
                    form = form.part(attach_key.clone(), part);
                    format!("attach://{attach_key}")
                }
                InputFile::Bytes { name, data } => {
                    let attach_key = format!("file{i}");
                    let mime = mime_guess::from_path(&name)
                        .first_or_octet_stream()
                        .essence_str()
                        .to_string();
                    let part = Part::bytes(data).file_name(name).mime_str(&mime)?;
                    form = form.part(attach_key.clone(), part);
                    format!("attach://{attach_key}")
                }
            };
            let mut obj = json!({ "type": kind, "media": media_str });
            if let Some(c) = caption {
                obj["caption"] = Value::String(c);
            }
            if let Some(pm) = parse_mode {
                obj["parse_mode"] = Value::String(pm);
            }
            items.push(obj);
        }

        form = form.text("media", serde_json::to_string(&items)?);
        form = add_extra_to_form(form, &extra);
        self.call_multipart("sendMediaGroup", form).await
    }

    pub async fn send_poll(
        &self,
        chat_id: i64,
        question: &str,
        options: Vec<String>,
        extra: Value,
    ) -> Result<Message> {
        let base = json!({
            "chat_id": chat_id,
            "question": question,
            "options": options,
        });
        self.call("sendPoll", merge_extra(base, extra)).await
    }

    pub async fn stop_poll(&self, chat_id: i64, message_id: i64) -> Result<Poll> {
        self.call(
            "stopPoll",
            json!({ "chat_id": chat_id, "message_id": message_id }),
        )
        .await
    }

    pub async fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        extra: Value,
    ) -> Result<Value> {
        let base = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
        });
        self.call("editMessageText", merge_extra(base, extra)).await
    }

    pub async fn edit_message_reply_markup(
        &self,
        chat_id: i64,
        message_id: i64,
        reply_markup: Option<Value>,
    ) -> Result<Value> {
        let mut params = json!({ "chat_id": chat_id, "message_id": message_id });
        if let Some(rm) = reply_markup {
            params["reply_markup"] = rm;
        }
        self.call("editMessageReplyMarkup", params).await
    }

    pub async fn edit_forum_topic(
        &self,
        chat_id: i64,
        message_thread_id: i64,
        name: &str,
    ) -> Result<bool> {
        self.call(
            "editForumTopic",
            json!({
                "chat_id": chat_id,
                "message_thread_id": message_thread_id,
                "name": name,
            }),
        )
        .await
    }

    pub async fn create_forum_topic(&self, chat_id: i64, name: &str) -> Result<ForumTopic> {
        self.call(
            "createForumTopic",
            json!({ "chat_id": chat_id, "name": name }),
        )
        .await
    }

    pub async fn close_forum_topic(&self, chat_id: i64, message_thread_id: i64) -> Result<bool> {
        self.call(
            "closeForumTopic",
            json!({
                "chat_id": chat_id,
                "message_thread_id": message_thread_id,
            }),
        )
        .await
    }

    pub async fn delete_message(&self, chat_id: i64, message_id: i64) -> Result<bool> {
        self.call(
            "deleteMessage",
            json!({ "chat_id": chat_id, "message_id": message_id }),
        )
        .await
    }

    pub async fn set_message_reaction(
        &self,
        chat_id: i64,
        message_id: i64,
        reaction: Value,
        is_big: bool,
    ) -> Result<bool> {
        self.call(
            "setMessageReaction",
            json!({
                "chat_id": chat_id,
                "message_id": message_id,
                "reaction": reaction,
                "is_big": is_big,
            }),
        )
        .await
    }

    pub async fn pin_chat_message(
        &self,
        chat_id: i64,
        message_id: i64,
        disable_notification: bool,
    ) -> Result<bool> {
        self.call(
            "pinChatMessage",
            json!({
                "chat_id": chat_id,
                "message_id": message_id,
                "disable_notification": disable_notification,
            }),
        )
        .await
    }

    pub async fn get_chat_member(&self, chat_id: i64, user_id: i64) -> Result<ChatMember> {
        self.call(
            "getChatMember",
            json!({ "chat_id": chat_id, "user_id": user_id }),
        )
        .await
    }

    pub async fn set_my_commands(&self, commands: &[BotCommand]) -> Result<bool> {
        self.call("setMyCommands", json!({ "commands": commands }))
            .await
    }

    pub async fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: Option<&str>,
        show_alert: bool,
    ) -> Result<bool> {
        let mut params = json!({
            "callback_query_id": callback_query_id,
            "show_alert": show_alert,
        });
        if let Some(t) = text {
            params["text"] = Value::String(t.to_string());
        }
        self.call("answerCallbackQuery", params).await
    }
}
