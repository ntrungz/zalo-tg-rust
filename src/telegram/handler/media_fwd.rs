use super::text::get_zalo_quote;
use super::{
    extract_all_send_msg_ids, extract_send_msg_id, now_ms, now_sec, save_sent_and_quote,
    zalo_err_code, SendingGuard,
};
use crate::config;
use crate::store::{msg_store, sent_msg_store, MediaGroupItem, MediaGroupMeta, ZaloQuoteData};
use crate::telegram::api::tg;
use crate::telegram::bot::Ctx;
use crate::telegram::types::Message;
use crate::util::format::escape_html;
use crate::util::media::{
    clean_temp, convert_sticker_to_png, convert_to_m4a, convert_webm_to_gif, download_to_temp,
    extract_video_thumbnail,
};
use crate::util::zalo_retry::{is_transient_network_error, with_zalo_retry};
use crate::zalo::zca::models::{
    AttachmentSource, ImageMetadata, MessageContent, MessageStyle, SendMessageMention,
    SendMessageQuote, SendVideoOptions, SendVoiceOptions, ThreadType,
};
use crate::zalo::zca::ZaloApi;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub(super) fn tg_file_limit() -> u64 {
    if config::get().telegram.local_server.is_some() {
        2 * 1024 * 1024 * 1024 // 2 GB
    } else {
        20 * 1024 * 1024 // 20 MB
    }
}

fn tg_file_limit_label() -> &'static str {
    if config::get().telegram.local_server.is_some() {
        "2 GB"
    } else {
        "20 MB"
    }
}

struct TempFiles(Vec<PathBuf>);

impl TempFiles {
    fn new() -> Self {
        Self(Vec::new())
    }
    fn push(&mut self, p: PathBuf) {
        self.0.push(p);
    }
    async fn cleanup(mut self) {
        for p in self.0.drain(..) {
            clean_temp(&p).await;
        }
    }
}

pub(super) async fn notify_send_error(
    zalo_id: &str,
    thread_type: ThreadType,
    topic_id: i64,
    action: &str,
    err: &anyhow::Error,
    error_notified: &mut bool,
) {
    *error_notified = true;
    let err_msg = err.to_string();
    let code = zalo_err_code(err);
    crate::log_error!(
        "[TG→Zalo] {action} failed (zaloId={zalo_id}, type={}): {err_msg}",
        thread_type.as_u8()
    );

    let hint = if is_transient_network_error(err) {
        "\n💡 <i>Lỗi mạng tạm thời — đã thử lại 4 lần nhưng không thành công. Kiểm tra kết nối mạng.</i>"
    } else if code == Some(114) {
        if thread_type == ThreadType::User {
            "\n💡 <i>Zalo từ chối: chưa kết bạn hoặc người dùng đã bật giới hạn tin nhắn từ người lạ.</i>"
        } else {
            "\n💡 <i>Zalo từ chối tham số (code 114).</i>"
        }
    } else if code == Some(-216) {
        "\n💡 <i>Phiên đăng nhập Zalo hết hạn. Dùng /login để đăng nhập lại.</i>"
    } else {
        ""
    };

    let code_suffix = code.map(|c| format!(" (code {c})")).unwrap_or_default();
    let _ = tg()
        .send_message(
            config::get().telegram.group_id,
            &format!(
                "⚠️ Gửi thất bại: <b>{}</b>\n<code>{}{}</code>{hint}",
                escape_html(action),
                escape_html(&err_msg),
                escape_html(&code_suffix)
            ),
            json!({ "message_thread_id": topic_id, "parse_mode": "HTML" }),
        )
        .await;
}

async fn notify_too_big(
    zalo_id: &str,
    thread_type: ThreadType,
    topic_id: i64,
    filename: &str,
    size_bytes: Option<u64>,
    error_notified: &mut bool,
) {
    let size_mb = size_bytes
        .filter(|&b| b > 0)
        .map(|b| format!(" ({:.1} MB)", b as f64 / 1024.0 / 1024.0))
        .unwrap_or_default();
    let err = anyhow::anyhow!(
        "File{size_mb} vượt giới hạn {} của Telegram Bot API — không thể tải xuống",
        tg_file_limit_label()
    );
    notify_send_error(
        zalo_id,
        thread_type,
        topic_id,
        &format!("sendAttachment({filename})"),
        &err,
        error_notified,
    )
    .await;
}

async fn resolve_tg_file_link(
    ctx: &Ctx,
    file_id: &str,
    filename: &str,
    file_size: Option<u64>,
    zalo_id: &str,
    thread_type: ThreadType,
    topic_id: i64,
    error_notified: &mut bool,
) -> anyhow::Result<Option<String>> {
    match tg().get_file_link(file_id).await {
        Ok(link) => Ok(Some(link)),
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("file is too big") {
                notify_too_big(
                    zalo_id,
                    thread_type,
                    topic_id,
                    filename,
                    file_size,
                    error_notified,
                )
                .await;
                return Ok(None);
            }
            if config::get().telegram.local_server.is_some()
                && (msg.contains("wrong file_id") || msg.contains("temporarily unavailable"))
            {
                crate::log_warn!(
                    "[TG→Zalo] Local server can't resolve file_id, falling back to official API: {filename}"
                );
                let token = &config::get().telegram.token;
                let fallback_res: anyhow::Result<String> = async {
                    let client = reqwest::Client::builder()
                        .timeout(Duration::from_secs(10))
                        .build()?;
                    let resp: Value = client
                        .get(format!("https://api.telegram.org/bot{token}/getFile"))
                        .query(&[("file_id", file_id)])
                        .send()
                        .await?
                        .json()
                        .await?;
                    let file_path = resp
                        .pointer("/result/file_path")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| anyhow::anyhow!("No file_path from official API"))?;
                    Ok(format!(
                        "https://api.telegram.org/file/bot{token}/{file_path}"
                    ))
                }
                .await;

                match fallback_res {
                    Ok(url) => return Ok(Some(url)),
                    Err(fb_err) => {
                        crate::log_error!("[TG→Zalo] Official API fallback failed: {fb_err}");
                        let _ = ctx
                            .reply(
                                &format!("⚠️ Không thể tải file \"{filename}\". Hãy gửi lại file."),
                                json!({ "message_thread_id": topic_id }),
                            )
                            .await;
                        return Ok(None);
                    }
                }
            }
            Err(err)
        }
    }
}

fn build_attachment_source(
    local_path: &Path,
    filename: &str,
    force_file: bool,
) -> anyhow::Result<AttachmentSource> {
    let ext = Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let can_force_file = ext == "mp4";
    let is_media_ext = matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "mp4"
    );
    if !is_media_ext || (force_file && can_force_file) {
        let bytes = std::fs::read(local_path)?;
        let total_size = bytes.len() as u64;
        Ok(AttachmentSource::Bytes {
            filename: filename.to_string(),
            data: bytes,
            metadata: Some(ImageMetadata {
                width: 0,
                height: 0,
                total_size,
            }),
        })
    } else {
        Ok(AttachmentSource::Path(local_path.to_path_buf()))
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn send_attachment(
    ctx: &Ctx,
    msg: &Message,
    api: &Arc<ZaloApi>,
    zalo_id: &str,
    thread_type: ThreadType,
    thread_type_u8: u8,
    topic_id: i64,
    file_id: &str,
    filename: &str,
    file_size: Option<u64>,
    caption: Option<&str>,
    caption_mentions: &[SendMessageMention],
    caption_styles: &[MessageStyle],
    force_file: bool,
    error_notified: &mut bool,
) {
    if let Some(sz) = file_size {
        if sz > tg_file_limit() {
            notify_too_big(
                zalo_id,
                thread_type,
                topic_id,
                filename,
                file_size,
                error_notified,
            )
            .await;
            return;
        }
    }

    let reply_to_msg_id = msg.reply_to_message.as_ref().map(|r| r.message_id);
    let zalo_quote = get_zalo_quote(reply_to_msg_id);

    let file_link = match resolve_tg_file_link(
        ctx,
        file_id,
        filename,
        file_size,
        zalo_id,
        thread_type,
        topic_id,
        error_notified,
    )
    .await
    {
        Ok(Some(url)) => url,
        Ok(None) => return,
        Err(err) => {
            notify_send_error(
                zalo_id,
                thread_type,
                topic_id,
                &format!("sendAttachment({filename})"),
                &err,
                error_notified,
            )
            .await;
            return;
        }
    };

    let local_path = match download_to_temp(&file_link, Some(filename), 3).await {
        Ok(p) => p,
        Err(err) => {
            notify_send_error(
                zalo_id,
                thread_type,
                topic_id,
                &format!("sendAttachment({filename})"),
                &err,
                error_notified,
            )
            .await;
            return;
        }
    };

    let mut temps = TempFiles::new();
    temps.push(local_path.clone());

    let _sending = SendingGuard::new(zalo_id);
    crate::log_info!(
        "[TG→Zalo] Sending {filename} → zaloId={zalo_id} type={}",
        thread_type.as_u8()
    );

    let effective_caption = caption.unwrap_or("").to_string();
    let attachment_source = match build_attachment_source(&local_path, filename, force_file) {
        Ok(src) => vec![src],
        Err(err) => {
            notify_send_error(
                zalo_id,
                thread_type,
                topic_id,
                &format!("sendAttachment({filename})"),
                &err,
                error_notified,
            )
            .await;
            drop(_sending);
            temps.cleanup().await;
            return;
        }
    };

    let content_with_quote = MessageContent {
        msg: effective_caption.clone(),
        styles: if effective_caption.is_empty() {
            Vec::new()
        } else {
            caption_styles.to_vec()
        },
        mentions: caption_mentions.to_vec(),
        quote: if !effective_caption.is_empty() {
            zalo_quote.clone()
        } else {
            None
        },
        attachments: attachment_source.clone(),
        ..Default::default()
    };

    let res = match with_zalo_retry("send_attachment", || {
        let c = content_with_quote.clone();
        let a = api.clone();
        let zid = zalo_id.to_string();
        async move { a.send_message(c, &zid, thread_type).await }
    })
    .await
    {
        Ok(v) => Ok(v),
        Err(err) if zalo_err_code(&err) == Some(114) && content_with_quote.quote.is_some() => {
            crate::log_warn!("[TG→Zalo] code 114 on attachment+quote, retrying without quote");
            let content_no_quote = MessageContent {
                quote: None,
                ..content_with_quote
            };
            with_zalo_retry("send_attachment_no_quote", || {
                let c = content_no_quote.clone();
                let a = api.clone();
                let zid = zalo_id.to_string();
                async move { a.send_message(c, &zid, thread_type).await }
            })
            .await
        }
        Err(err) => Err(err),
    };

    match res {
        Ok(val) => {
            if let Some(zalo_msg_id) = extract_send_msg_id(&val) {
                save_sent_and_quote(
                    msg.message_id,
                    &zalo_msg_id,
                    api.get_own_id(),
                    zalo_id,
                    thread_type_u8,
                    &effective_caption,
                );
            }
            crate::log_info!("[TG→Zalo] Send OK: {filename}");
        }
        Err(err) => {
            notify_send_error(
                zalo_id,
                thread_type,
                topic_id,
                &format!("sendAttachment({filename})"),
                &err,
                error_notified,
            )
            .await;
        }
    }

    drop(_sending);
    temps.cleanup().await;
}

pub(super) async fn flush_media_group(
    api: Arc<ZaloApi>,
    items: Vec<MediaGroupItem>,
    meta: MediaGroupMeta,
) {
    let zalo_quote: Option<SendMessageQuote> = get_zalo_quote(meta.reply_to_msg_id);
    let caption = items
        .first()
        .and_then(|i| i.caption.clone())
        .unwrap_or_default();
    let cap_mentions: Vec<SendMessageMention> = items
        .first()
        .map(|i| {
            i.caption_mentions
                .iter()
                .map(|m| SendMessageMention {
                    pos: m.pos,
                    uid: m.uid.clone(),
                    len: m.len,
                })
                .collect()
        })
        .unwrap_or_default();
    let own_uid = api.get_own_id().to_string();
    let thread_type = if meta.thread_type == 1 {
        ThreadType::Group
    } else {
        ThreadType::User
    };
    let limit = tg_file_limit();

    let mut grouped_items = Vec::new();
    let mut video_items = Vec::new();
    for item in items {
        if item.file_size.unwrap_or(0) > limit {
            continue;
        }
        if item.is_video {
            video_items.push(item);
        } else {
            grouped_items.push(item);
        }
    }

    let _sending = SendingGuard::new(&meta.zalo_id);

    // ── Photos: one native Zalo group layout ──
    if !grouped_items.is_empty() {
        let mut photo_temps = TempFiles::new();
        let mut photo_paths = Vec::new();
        let mut photo_tg_ids = Vec::new();
        for item in &grouped_items {
            let Ok(link) = tg().get_file_link(&item.file_id).await else {
                continue;
            };
            if let Ok(lp) = download_to_temp(&link, Some(&item.fname), 3).await {
                photo_temps.push(lp.clone());
                photo_paths.push(AttachmentSource::Path(lp));
                if let Some(tg_id) = item.tg_msg_id {
                    photo_tg_ids.push(tg_id);
                }
            }
        }
        if !photo_paths.is_empty() {
            let content = MessageContent {
                msg: caption.clone(),
                mentions: cap_mentions.clone(),
                quote: zalo_quote.clone(),
                attachments: photo_paths.clone(),
                ..Default::default()
            };
            if let Ok(send_result) = with_zalo_retry("send_media_group_photos", || {
                let c = content.clone();
                let a = api.clone();
                let zid = meta.zalo_id.clone();
                async move { a.send_message(c, &zid, thread_type).await }
            })
            .await
            {
                let zalo_msg_ids = extract_all_send_msg_ids(&send_result);
                if !zalo_msg_ids.is_empty() {
                    let att_start = usize::from(
                        send_result
                            .pointer("/message/msgId")
                            .map(|v| !v.is_null())
                            .unwrap_or(false),
                    );
                    for (i, tg_id) in photo_tg_ids.iter().copied().enumerate() {
                        let idx = (att_start + i).min(zalo_msg_ids.len() - 1);
                        let msg_id_for_item = zalo_msg_ids[idx].clone();
                        sent_msg_store().save(
                            tg_id,
                            crate::store::SentMsgInfo {
                                msg_ids: zalo_msg_ids.clone(),
                                zalo_id: meta.zalo_id.clone(),
                                thread_type: meta.thread_type,
                            },
                        );
                        msg_store().save(
                            tg_id,
                            std::slice::from_ref(&msg_id_for_item),
                            ZaloQuoteData {
                                msg_id: msg_id_for_item.clone(),
                                cli_msg_id: String::new(),
                                uid_from: own_uid.clone(),
                                ts: now_sec().to_string(),
                                msg_type: "webchat".to_string(),
                                content: Value::String(if caption.is_empty() {
                                    "Media group".to_string()
                                } else {
                                    caption.clone()
                                }),
                                ttl: 0,
                                zalo_id: meta.zalo_id.clone(),
                                thread_type: meta.thread_type,
                            },
                        );
                    }
                    crate::log_info!(
                        "[TG→Zalo] Media group photos sent: {} files, msgIds={:?}",
                        photo_paths.len(),
                        zalo_msg_ids
                    );
                }
            }
        }
        photo_temps.cleanup().await;
    }

    // ── Videos: upload each to CDN, send as inline playable video ──
    for item in video_items {
        let Ok(link) = tg().get_file_link(&item.file_id).await else {
            continue;
        };
        let Ok(local_video_path) = download_to_temp(&link, Some(&item.fname), 3).await else {
            continue;
        };
        let mut v_temps = TempFiles::new();
        v_temps.push(local_video_path.clone());

        let local_thumb_path = extract_video_thumbnail(&local_video_path).await.ok();
        if let Some(ref tp) = local_thumb_path {
            v_temps.push(tp.clone());
        }

        let video_res: anyhow::Result<()> = async {
            let uploads = with_zalo_retry("upload_video_group", || {
                let p = local_video_path.clone();
                let a = api.clone();
                let zid = meta.zalo_id.clone();
                async move {
                    a.upload_attachment(vec![AttachmentSource::Path(p)], &zid, thread_type)
                        .await
                }
            })
            .await?;

            let video_url = uploads
                .iter()
                .find(|r| r.get("fileType").and_then(|v| v.as_str()) == Some("video"))
                .and_then(|r| r.get("fileUrl").and_then(|v| v.as_str()))
                .map(|s| s.to_string());

            let Some(video_url) = video_url else {
                let bytes = tokio::fs::read(&local_video_path).await?;
                let total_size = bytes.len() as u64;
                let fallback_content = MessageContent {
                    msg: caption.clone(),
                    attachments: vec![AttachmentSource::Bytes {
                        filename: item.fname.clone(),
                        data: bytes,
                        metadata: Some(ImageMetadata {
                            width: 0,
                            height: 0,
                            total_size,
                        }),
                    }],
                    ..Default::default()
                };
                with_zalo_retry("send_video_group_fallback_bytes", || {
                    let c = fallback_content.clone();
                    let a = api.clone();
                    let zid = meta.zalo_id.clone();
                    async move { a.send_message(c, &zid, thread_type).await }
                })
                .await?;
                return Ok(());
            };

            let mut thumb_url = video_url.clone();
            if let Some(ref tp) = local_thumb_path {
                if let Ok(tu_list) = api
                    .upload_attachment(
                        vec![AttachmentSource::Path(tp.clone())],
                        &meta.zalo_id,
                        thread_type,
                    )
                    .await
                {
                    if let Some(u) = tu_list
                        .first()
                        .and_then(|v| v.get("normalUrl").and_then(|u| u.as_str()))
                    {
                        thumb_url = u.to_string();
                    }
                }
            }

            let opts = SendVideoOptions {
                video_url,
                thumbnail_url: thumb_url,
                msg: Some(caption.clone()),
                duration: Some(u64::from(item.video_duration.unwrap_or(0)) * 1000),
                width: Some(item.video_width.unwrap_or(0)),
                height: Some(item.video_height.unwrap_or(0)),
                ttl: None,
            };
            let result = with_zalo_retry("send_video_group", || {
                let o = opts.clone();
                let a = api.clone();
                let zid = meta.zalo_id.clone();
                async move { a.send_video(o, &zid, thread_type).await }
            })
            .await?;

            if let (Some(zalo_msg_id), Some(tg_id)) = (extract_send_msg_id(&result), item.tg_msg_id)
            {
                save_sent_and_quote(
                    tg_id,
                    &zalo_msg_id,
                    &own_uid,
                    &meta.zalo_id,
                    meta.thread_type,
                    if caption.is_empty() {
                        "Media group"
                    } else {
                        &caption
                    },
                );
            }
            Ok(())
        }
        .await;

        if let Err(err) = video_res {
            crate::log_error!(
                "[TG→Zalo] Media group video send failed, fallback to attachment: {err}"
            );
            let fallback = MessageContent {
                msg: caption.clone(),
                attachments: vec![AttachmentSource::Path(local_video_path.clone())],
                ..Default::default()
            };
            let _ = api.send_message(fallback, &meta.zalo_id, thread_type).await;
        }

        v_temps.cleanup().await;
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn forward_single_video(
    ctx: &Ctx,
    msg: &Message,
    api: &Arc<ZaloApi>,
    zalo_id: &str,
    thread_type: ThreadType,
    thread_type_u8: u8,
    topic_id: i64,
    file_id: &str,
    fname: &str,
    file_size: Option<u64>,
    width: u32,
    height: u32,
    duration: u32,
    cap: Option<&str>,
    cap_mentions: &[SendMessageMention],
    cap_styles: &[MessageStyle],
    error_notified: &mut bool,
) {
    if file_size.unwrap_or(0) > tg_file_limit() {
        notify_too_big(
            zalo_id,
            thread_type,
            topic_id,
            fname,
            file_size,
            error_notified,
        )
        .await;
        return;
    }

    let file_link = match resolve_tg_file_link(
        ctx,
        file_id,
        fname,
        file_size,
        zalo_id,
        thread_type,
        topic_id,
        error_notified,
    )
    .await
    {
        Ok(Some(url)) => url,
        Ok(None) => return,
        Err(err) => {
            notify_send_error(
                zalo_id,
                thread_type,
                topic_id,
                &format!("sendVideo({fname})"),
                &err,
                error_notified,
            )
            .await;
            return;
        }
    };

    let local_video_path = match download_to_temp(&file_link, Some(fname), 3).await {
        Ok(p) => p,
        Err(err) => {
            notify_send_error(
                zalo_id,
                thread_type,
                topic_id,
                &format!("sendVideo({fname})"),
                &err,
                error_notified,
            )
            .await;
            return;
        }
    };

    let mut temps = TempFiles::new();
    temps.push(local_video_path.clone());

    let local_thumb_path = extract_video_thumbnail(&local_video_path).await.ok();
    if let Some(ref tp) = local_thumb_path {
        temps.push(tp.clone());
    }

    let res: anyhow::Result<bool> = async {
        let uploads = with_zalo_retry("upload_video", || {
            let p = local_video_path.clone();
            let a = api.clone();
            let zid = zalo_id.to_string();
            async move {
                a.upload_attachment(vec![AttachmentSource::Path(p)], &zid, thread_type)
                    .await
            }
        })
        .await?;

        let video_url = uploads
            .iter()
            .find(|r| r.get("fileType").and_then(|v| v.as_str()) == Some("video"))
            .and_then(|r| r.get("fileUrl").and_then(|v| v.as_str()))
            .map(|s| s.to_string());

        let Some(video_url) = video_url else {
            return Ok(false);
        };

        let mut thumb_url = video_url.clone();
        if let Some(ref tp) = local_thumb_path {
            if let Ok(tu_list) = api
                .upload_attachment(
                    vec![AttachmentSource::Path(tp.clone())],
                    zalo_id,
                    thread_type,
                )
                .await
            {
                if let Some(u) = tu_list
                    .first()
                    .and_then(|v| v.get("normalUrl").and_then(|u| u.as_str()))
                {
                    thumb_url = u.to_string();
                }
            }
        }

        let _sending = SendingGuard::new(zalo_id);
        let opts = SendVideoOptions {
            video_url,
            thumbnail_url: thumb_url,
            msg: Some(cap.unwrap_or("").to_string()),
            duration: Some(u64::from(duration) * 1000),
            width: Some(width),
            height: Some(height),
            ttl: None,
        };
        let result = with_zalo_retry("send_video", || {
            let o = opts.clone();
            let a = api.clone();
            let zid = zalo_id.to_string();
            async move { a.send_video(o, &zid, thread_type).await }
        })
        .await?;

        if let Some(zalo_msg_id) = extract_send_msg_id(&result) {
            save_sent_and_quote(
                msg.message_id,
                &zalo_msg_id,
                api.get_own_id(),
                zalo_id,
                thread_type_u8,
                cap.unwrap_or(""),
            );
        }
        Ok(true)
    }
    .await;

    temps.cleanup().await;

    match res {
        Ok(true) => {}
        Ok(false) => {
            send_attachment(
                ctx,
                msg,
                api,
                zalo_id,
                thread_type,
                thread_type_u8,
                topic_id,
                file_id,
                fname,
                file_size,
                cap,
                cap_mentions,
                cap_styles,
                false,
                error_notified,
            )
            .await;
        }
        Err(err) => {
            crate::log_error!("[TG→Zalo] sendVideo failed, fallback to attachment: {err}");
            send_attachment(
                ctx,
                msg,
                api,
                zalo_id,
                thread_type,
                thread_type_u8,
                topic_id,
                file_id,
                fname,
                file_size,
                cap,
                cap_mentions,
                cap_styles,
                false,
                error_notified,
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn forward_voice_or_audio(
    ctx: &Ctx,
    msg: &Message,
    api: &Arc<ZaloApi>,
    zalo_id: &str,
    thread_type: ThreadType,
    thread_type_u8: u8,
    topic_id: i64,
    file_id: &str,
    fname: &str,
    file_size: Option<u64>,
    cap: Option<&str>,
    cap_mentions: &[SendMessageMention],
    cap_styles: &[MessageStyle],
    error_notified: &mut bool,
) {
    if file_size.unwrap_or(0) > tg_file_limit() {
        notify_too_big(
            zalo_id,
            thread_type,
            topic_id,
            fname,
            file_size,
            error_notified,
        )
        .await;
        return;
    }

    let file_link = match resolve_tg_file_link(
        ctx,
        file_id,
        fname,
        file_size,
        zalo_id,
        thread_type,
        topic_id,
        error_notified,
    )
    .await
    {
        Ok(Some(url)) => url,
        Ok(None) => return,
        Err(err) => {
            notify_send_error(
                zalo_id,
                thread_type,
                topic_id,
                &format!("sendVoice({fname})"),
                &err,
                error_notified,
            )
            .await;
            return;
        }
    };

    let src_path = match download_to_temp(&file_link, Some(fname), 3).await {
        Ok(p) => p,
        Err(err) => {
            notify_send_error(
                zalo_id,
                thread_type,
                topic_id,
                &format!("sendVoice({fname})"),
                &err,
                error_notified,
            )
            .await;
            return;
        }
    };

    let mut temps = TempFiles::new();
    temps.push(src_path.clone());

    let res: anyhow::Result<()> = async {
        let m4a_path = convert_to_m4a(&src_path).await?;
        temps.push(m4a_path.clone());

        let uploaded = with_zalo_retry("upload_voice", || {
            let p = m4a_path.clone();
            let a = api.clone();
            let zid = zalo_id.to_string();
            async move {
                a.upload_attachment(vec![AttachmentSource::Path(p)], &zid, thread_type)
                    .await
            }
        })
        .await?;

        let voice_url = uploaded
            .first()
            .and_then(|v| v.get("fileUrl").and_then(|u| u.as_str()))
            .ok_or_else(|| anyhow::anyhow!("No fileUrl from uploadAttachment"))?
            .to_string();

        crate::log_info!("[TG→Zalo] Sending voice → {voice_url}");
        let _sending = SendingGuard::new(zalo_id);
        let voice_res = with_zalo_retry("send_voice", || {
            let vu = voice_url.clone();
            let a = api.clone();
            let zid = zalo_id.to_string();
            async move {
                a.send_voice(
                    SendVoiceOptions {
                        voice_url: vu,
                        ttl: None,
                    },
                    &zid,
                    thread_type,
                )
                .await
            }
        })
        .await?;

        if let Some(voice_msg_id) = extract_send_msg_id(&voice_res) {
            save_sent_and_quote(
                msg.message_id,
                &voice_msg_id,
                api.get_own_id(),
                zalo_id,
                thread_type_u8,
                "[Voice]",
            );
        }
        if let Some(c) = cap.filter(|s| !s.is_empty()) {
            let text_content = MessageContent {
                msg: c.to_string(),
                mentions: cap_mentions.to_vec(),
                styles: cap_styles.to_vec(),
                ..Default::default()
            };
            let _ = api.send_message(text_content, zalo_id, thread_type).await;
        }
        crate::log_info!("[TG→Zalo] Voice sent OK");
        Ok(())
    }
    .await;

    temps.cleanup().await;

    if let Err(err) = res {
        crate::log_error!("[TG→Zalo] Voice convert/send failed, falling back to file: {err}");
        send_attachment(
            ctx,
            msg,
            api,
            zalo_id,
            thread_type,
            thread_type_u8,
            topic_id,
            file_id,
            fname,
            file_size,
            cap,
            cap_mentions,
            cap_styles,
            false,
            error_notified,
        )
        .await;
    }
}

async fn send_rendered_sticker(
    api: &Arc<ZaloApi>,
    tg_msg_id: i64,
    zalo_id: &str,
    thread_type: ThreadType,
    thread_type_u8: u8,
    local_path: &Path,
) -> anyhow::Result<()> {
    let _sending = SendingGuard::new(zalo_id);
    let content = MessageContent {
        msg: String::new(),
        attachments: vec![AttachmentSource::Path(local_path.to_path_buf())],
        ..Default::default()
    };
    let send_result = with_zalo_retry("send_rendered_sticker", || {
        let c = content.clone();
        let a = api.clone();
        let zid = zalo_id.to_string();
        async move { a.send_message(c, &zid, thread_type).await }
    })
    .await?;

    let zalo_msg_id = extract_send_msg_id(&send_result)
        .ok_or_else(|| anyhow::anyhow!("Zalo returned no msgId for rendered sticker"))?;
    save_sent_and_quote(
        tg_msg_id,
        &zalo_msg_id,
        api.get_own_id(),
        zalo_id,
        thread_type_u8,
        "[Sticker]",
    );
    Ok(())
}

pub(super) async fn forward_sticker(
    ctx: &Ctx,
    msg: &Message,
    api: &Arc<ZaloApi>,
    zalo_id: &str,
    thread_type: ThreadType,
    thread_type_u8: u8,
    topic_id: i64,
    error_notified: &mut bool,
) {
    let Some(sticker) = msg.sticker.as_ref() else {
        return;
    };

    if sticker.is_video {
        let mut temps = TempFiles::new();
        let res: anyhow::Result<()> = async {
            let link = tg().get_file_link(&sticker.file_id).await?;
            let webm_path =
                download_to_temp(&link, Some(&format!("sticker_{}.webm", now_ms())), 3).await?;
            temps.push(webm_path.clone());
            let gif_path = convert_webm_to_gif(&webm_path).await?;
            temps.push(gif_path.clone());
            send_rendered_sticker(
                api,
                msg.message_id,
                zalo_id,
                thread_type,
                thread_type_u8,
                &gif_path,
            )
            .await?;
            crate::log_info!(
                "[TG→Zalo] Video sticker rendered as GIF: msgId={}",
                msg.message_id
            );
            Ok(())
        }
        .await;
        temps.cleanup().await;

        if let Err(err) = res {
            crate::log_error!(
                "[TG→Zalo] sticker webm→gif failed, falling back to thumbnail: {err}"
            );
            if let Some(thumb) = sticker.thumbnail.as_ref().or(sticker.thumb.as_ref()) {
                send_attachment(
                    ctx,
                    msg,
                    api,
                    zalo_id,
                    thread_type,
                    thread_type_u8,
                    topic_id,
                    &thumb.file_id,
                    &format!("sticker_{}.jpg", now_ms()),
                    thumb.file_size,
                    None,
                    &[],
                    &[],
                    false,
                    error_notified,
                )
                .await;
            }
        }
        return;
    }

    if sticker.is_animated {
        // .tgs animated sticker: download thumbnail/thumb WebP -> PNG via convert_sticker_to_png,
        // or send sticker.emoji as text if no thumbnail.
        if let Some(thumb) = sticker.thumbnail.as_ref().or(sticker.thumb.as_ref()) {
            let mut temps = TempFiles::new();
            let res: anyhow::Result<()> = async {
                let link = tg().get_file_link(&thumb.file_id).await?;
                let webp_path =
                    download_to_temp(&link, Some(&format!("sticker_thumb_{}.webp", now_ms())), 3)
                        .await?;
                temps.push(webp_path.clone());
                match convert_sticker_to_png(&webp_path).await {
                    Ok(png_path) => {
                        temps.push(png_path.clone());
                        send_rendered_sticker(
                            api,
                            msg.message_id,
                            zalo_id,
                            thread_type,
                            thread_type_u8,
                            &png_path,
                        )
                        .await?;
                    }
                    Err(conv_err) => {
                        crate::log_warn!(
                            "[TG→Zalo] TGS thumbnail convert_sticker_to_png failed, sending thumbnail directly: {conv_err}"
                        );
                        send_rendered_sticker(
                            api,
                            msg.message_id,
                            zalo_id,
                            thread_type,
                            thread_type_u8,
                            &webp_path,
                        )
                        .await?;
                    }
                }
                Ok(())
            }
            .await;
            temps.cleanup().await;
            if res.is_ok() {
                return;
            }
            crate::log_warn!(
                "[TG→Zalo] TGS sticker thumbnail fallback failed, sending emoji as text"
            );
        }

        let emoji_text = sticker
            .emoji
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("[Sticker]");
        let _sending = SendingGuard::new(zalo_id);
        let content = MessageContent {
            msg: emoji_text.to_string(),
            ..Default::default()
        };
        if let Ok(val) = with_zalo_retry("send_tgs_emoji_fallback", || {
            let c = content.clone();
            let a = api.clone();
            let zid = zalo_id.to_string();
            async move { a.send_message(c, &zid, thread_type).await }
        })
        .await
        {
            if let Some(zalo_msg_id) = extract_send_msg_id(&val) {
                save_sent_and_quote(
                    msg.message_id,
                    &zalo_msg_id,
                    api.get_own_id(),
                    zalo_id,
                    thread_type_u8,
                    emoji_text,
                );
            }
        }
        return;
    }

    // Static sticker (.webp) -> lossless PNG
    let mut temps = TempFiles::new();
    let res: anyhow::Result<()> = async {
        let link = tg().get_file_link(&sticker.file_id).await?;
        let webp_path =
            download_to_temp(&link, Some(&format!("sticker_{}.webp", now_ms())), 3).await?;
        temps.push(webp_path.clone());
        let png_path = convert_sticker_to_png(&webp_path).await?;
        temps.push(png_path.clone());
        send_rendered_sticker(
            api,
            msg.message_id,
            zalo_id,
            thread_type,
            thread_type_u8,
            &png_path,
        )
        .await?;
        crate::log_info!(
            "[TG→Zalo] Static sticker rendered as PNG: msgId={}",
            msg.message_id
        );
        Ok(())
    }
    .await;
    temps.cleanup().await;

    if let Err(err) = res {
        crate::log_error!("[TG→Zalo] sticker webp→png failed, sending original: {err}");
        send_attachment(
            ctx,
            msg,
            api,
            zalo_id,
            thread_type,
            thread_type_u8,
            topic_id,
            &sticker.file_id,
            &format!("sticker_{}.webp", now_ms()),
            sticker.file_size,
            None,
            &[],
            &[],
            false,
            error_notified,
        )
        .await;
    }
}
