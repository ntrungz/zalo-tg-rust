use crate::config;
use crate::store::{msg_store, zalo_album_store, ZaloAlbumMeta, ZaloQuoteData};
use crate::telegram::api::{InputFile, MediaGroupInputItem};
use crate::telegram::types::Message;
use crate::util::format::{escape_html, group_caption};
use crate::util::media::{
    clean_temp, convert_sprite_sheet_to_gif, download_to_temp, download_to_temp_from_candidates,
    run_with_concurrency, sanitize_file_name, telegram_media_batches,
};
use crate::zalo::handler::media::{
    send_animation_with_fallback, telegram_error_description, telegram_media_file,
    telegram_media_file_with_name, tg_send_document, tg_send_media_group, tg_send_message,
    tg_send_photo, tg_send_sticker, tg_send_video, tg_send_voice, with_local_media_fallback,
};
use crate::zalo::types::{ZaloMediaContent, ZaloMessage};
use crate::zalo::zca::ZaloApi;
use anyhow::Result;
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

pub struct MsgDispatchCtx<'a> {
    pub api: &'a Arc<ZaloApi>,
    pub msg: &'a ZaloMessage,
    pub media: &'a ZaloMediaContent,
    pub zalo_id: &'a str,
    pub thread_type: u8,
    pub topic_id: i64,
    pub sender_uid: &'a str,
    pub bridge_sender_name: &'a str,
    pub caption: &'a str,
    pub tg_base: &'a Value,
    pub tg_opts: &'a Value,
    pub zalo_msg_ids: Vec<String>,
    pub zalo_quote_data: ZaloQuoteData,
}

fn ext_from_url(url: &str, default_ext: &str) -> String {
    let base = url.split('?').next().unwrap_or("");
    let path_part = base.split('#').next().unwrap_or("");
    if let Some(ext) = std::path::Path::new(path_part)
        .extension()
        .and_then(|e| e.to_str())
    {
        if !ext.is_empty() {
            return format!(".{}", ext.to_ascii_lowercase());
        }
    }
    default_ext.to_string()
}

fn value_as_i64(v: Option<&Value>) -> Option<i64> {
    let val = v?;
    match val {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_as_u32(v: Option<&Value>) -> Option<u32> {
    value_as_i64(v).and_then(|n| u32::try_from(n).ok())
}

async fn await_early_or_download(
    handle: Option<tokio::task::JoinHandle<Result<PathBuf>>>,
    url: &str,
    fallback_name: &str,
) -> Result<PathBuf> {
    if let Some(h) = handle {
        if let Ok(res) = h.await {
            return res;
        }
    }
    download_to_temp(url, Some(fallback_name), 3).await
}

pub async fn handle_photo(ctx: MsgDispatchCtx<'_>) -> Result<()> {
    let hd_url = ctx.media.params.as_deref().and_then(|p| {
        serde_json::from_str::<Value>(p)
            .ok()
            .and_then(|v| v.get("hd").and_then(|h| h.as_str()).map(|s| s.to_string()))
    });
    let mut seen_urls = HashSet::new();
    let mut photo_urls = Vec::new();
    for cand in [hd_url, ctx.media.href.clone(), ctx.media.thumb.clone()]
        .into_iter()
        .flatten()
    {
        let trimmed = cand.trim().to_string();
        if !trimmed.is_empty() && seen_urls.insert(trimmed.clone()) {
            photo_urls.push(trimmed);
        }
    }
    let Some(url) = photo_urls.first().cloned() else {
        eprintln!("[ZaloHandler] Photo: no URL found in content");
        return Ok(());
    };
    let photo_caption = ctx
        .media
        .title
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let childnumber = ctx.media.childnumber.unwrap_or(0);
    let album_key = format!("{}:{}", ctx.zalo_id, ctx.sender_uid);
    let url_preview: String = url.chars().take(80).collect();
    println!(
        "[ZaloHandler] Photo: msgId={} childnumber={childnumber} group={} url={url_preview}...",
        ctx.msg.data.msg_id,
        ctx.thread_type == 1
    );

    let fallback_urls = photo_urls.into_iter().skip(1).collect();
    zalo_album_store().add(
        album_key,
        url,
        ctx.zalo_msg_ids,
        photo_caption,
        ZaloAlbumMeta {
            sender_name: ctx.bridge_sender_name.to_string(),
            topic_id: ctx.topic_id,
            tg_base: ctx.tg_base.clone(),
            zalo_quote: Some(ctx.zalo_quote_data),
        },
        fallback_urls,
        |buf| async move {
            let group_id = config::get().telegram.group_id;
            if buf.items.len() == 1 {
                let item = &buf.items[0];
                let mut cands = Vec::with_capacity(1 + item.fallback_urls.len());
                cands.push(item.url.clone());
                cands.extend(item.fallback_urls.clone());
                let fname = format!("photo_{}.jpg", Utc::now().timestamp_millis());
                let local_path =
                    match download_to_temp_from_candidates(&cands, Some(&fname), 3).await {
                        Ok(p) => p,
                        Err(dl_err) => {
                            eprintln!("[ZaloHandler] Photo download failed after retries: {dl_err}");
                            let mut extra = buf.tg_base.clone();
                            extra["parse_mode"] = json!("HTML");
                            let notice = format!(
                                "{}\n⚠️ <i>Không thể tải ảnh từ Zalo (lỗi mạng). Vui lòng yêu cầu gửi lại.</i>",
                                group_caption(&buf.sender_name)
                            );
                            let _ = tg_send_message(group_id, &notice, extra).await;
                            return;
                        }
                    };
                let cap = match &buf.caption {
                    Some(c) => format!("{}\n{}", group_caption(&buf.sender_name), escape_html(c)),
                    None => group_caption(&buf.sender_name),
                };
                let send_res = with_local_media_fallback(
                    |force_multipart| {
                        let mut extra = buf.tg_base.clone();
                        extra["parse_mode"] = json!("HTML");
                        extra["caption"] = json!(cap);
                        let lp = local_path.clone();
                        async move {
                            tg_send_photo(
                                group_id,
                                telegram_media_file(&lp, force_multipart),
                                extra,
                            )
                            .await
                        }
                    },
                    "Photo upload",
                )
                .await;
                clean_temp(&local_path).await;
                if let Ok(sent) = send_res {
                    if let Some(q) = item.zalo_quote.clone() {
                        msg_store().save(sent.message_id, &item.msg_ids, q);
                    }
                    println!(
                        "[Zalo→TG] Photo sent: topic={} msgId={}",
                        buf.topic_id, sent.message_id
                    );
                }
                return;
            }

            let items_arc = Arc::new(buf.items);
            let indices: Vec<usize> = (0..items_arc.len()).collect();
            let dl_results = run_with_concurrency(indices, 4, {
                let items = Arc::clone(&items_arc);
                move |idx, _| {
                    let item = items[idx].clone();
                    async move {
                        let mut cands = Vec::with_capacity(1 + item.fallback_urls.len());
                        cands.push(item.url.clone());
                        cands.extend(item.fallback_urls.clone());
                        let fname = format!("photo_{}_{idx}.jpg", Utc::now().timestamp_millis());
                        let lp =
                            download_to_temp_from_candidates(&cands, Some(&fname), 3).await?;
                        Ok((lp, item))
                    }
                }
            })
            .await;

            let mut downloaded = Vec::new();
            for res in dl_results {
                match res {
                    Ok(pair) => downloaded.push(pair),
                    Err(e) => eprintln!("[ZaloHandler] Album: skipping failed photo download: {e}"),
                }
            }
            if downloaded.is_empty() {
                eprintln!(
                    "[ZaloHandler] Album: all {} photo download(s) failed — notifying user",
                    items_arc.len()
                );
                let mut extra = buf.tg_base.clone();
                extra["parse_mode"] = json!("HTML");
                let notice = format!(
                    "{}\n⚠️ <i>Không thể tải {} ảnh từ Zalo (lỗi mạng). Vui lòng yêu cầu gửi lại.</i>",
                    group_caption(&buf.sender_name),
                    items_arc.len()
                );
                let _ = tg_send_message(group_id, &notice, extra).await;
                return;
            }

            let local_paths: Vec<PathBuf> =
                downloaded.iter().map(|(lp, _)| lp.clone()).collect();
            let caption_text = match &buf.caption {
                Some(c) => format!("{}\n{}", group_caption(&buf.sender_name), escape_html(c)),
                None => group_caption(&buf.sender_name),
            };

            let batches = telegram_media_batches(&local_paths, 10);
            let mut offset = 0usize;
            let mut total_sent = 0usize;
            for (batch_idx, batch) in batches.iter().enumerate() {
                let is_first = batch_idx == 0;
                let sent_msgs: Result<Vec<Message>> = if batch.len() == 1 {
                    let lp = batch[0].clone();
                    with_local_media_fallback(
                        |force_multipart| {
                            let mut extra = buf.tg_base.clone();
                            if is_first && !caption_text.is_empty() {
                                extra["caption"] = json!(caption_text);
                                extra["parse_mode"] = json!("HTML");
                            }
                            let lp = lp.clone();
                            async move {
                                let m = tg_send_photo(
                                    group_id,
                                    telegram_media_file(&lp, force_multipart),
                                    extra,
                                )
                                .await?;
                                Ok(vec![m])
                            }
                        },
                        "Photo upload",
                    )
                    .await
                } else {
                    with_local_media_fallback(
                        |force_multipart| {
                            let media_items: Vec<MediaGroupInputItem> = batch
                                .iter()
                                .enumerate()
                                .map(|(j, lp)| MediaGroupInputItem::Photo {
                                    media: telegram_media_file(lp, force_multipart),
                                    caption: if is_first && j == 0 && !caption_text.is_empty() {
                                        Some(caption_text.clone())
                                    } else {
                                        None
                                    },
                                    parse_mode: if is_first && j == 0 && !caption_text.is_empty() {
                                        Some("HTML".to_string())
                                    } else {
                                        None
                                    },
                                })
                                .collect();
                            let mut extra = buf.tg_base.clone();
                            extra["message_thread_id"] = json!(buf.topic_id);
                            async move { tg_send_media_group(group_id, media_items, extra).await }
                        },
                        "Photo album upload",
                    )
                    .await
                };

                if let Ok(msgs) = sent_msgs {
                    total_sent += msgs.len();
                    for (i, m) in msgs.iter().enumerate() {
                        if let Some((_, item)) = downloaded.get(offset + i) {
                            if let Some(q) = item.zalo_quote.clone() {
                                msg_store().save(m.message_id, &item.msg_ids, q);
                            }
                        }
                    }
                }
                offset += batch.len();
            }
            println!(
                "[Zalo→TG] Photo album sent: topic={} photos={total_sent}",
                buf.topic_id
            );

            for lp in local_paths {
                clean_temp(&lp).await;
            }
        },
    );
    Ok(())
}

pub async fn handle_doodle(ctx: MsgDispatchCtx<'_>) -> Result<()> {
    let group_id = config::get().telegram.group_id;
    let Some(url) = ctx.media.href.clone().or_else(|| ctx.media.thumb.clone()) else {
        eprintln!("[ZaloHandler] Doodle: no URL");
        return Ok(());
    };
    let fname = format!("doodle_{}.jpg", Utc::now().timestamp_millis());
    let local_path = download_to_temp(&url, Some(&fname), 3).await?;
    let res = tg_send_photo(
        group_id,
        InputFile::Path(local_path.clone()),
        ctx.tg_opts.clone(),
    )
    .await;
    clean_temp(&local_path).await;
    let sent = res?;
    msg_store().save(sent.message_id, &ctx.zalo_msg_ids, ctx.zalo_quote_data);
    Ok(())
}

pub async fn handle_gif(
    ctx: MsgDispatchCtx<'_>,
    early_dl_handle: Option<tokio::task::JoinHandle<Result<PathBuf>>>,
) -> Result<()> {
    let group_id = config::get().telegram.group_id;
    let Some(url) = ctx.media.href.clone().or_else(|| ctx.media.thumb.clone()) else {
        eprintln!("[ZaloHandler] GIF: no URL found in content");
        return Ok(());
    };
    let ext = ext_from_url(&url, ".mp4");
    let local_path = match await_early_or_download(
        early_dl_handle,
        &url,
        &format!("gif_{}{ext}", Utc::now().timestamp_millis()),
    )
    .await
    {
        Ok(p) => p,
        Err(dl_err) => {
            eprintln!("[ZaloHandler] GIF download failed after retries: {dl_err}");
            let mut extra = ctx.tg_base.clone();
            extra["parse_mode"] = json!("HTML");
            let _ = tg_send_message(
                group_id,
                &format!(
                    "{}\n⚠️ <i>Không thể tải GIF từ Zalo (lỗi mạng). Vui lòng yêu cầu gửi lại.</i>",
                    ctx.caption
                ),
                extra,
            )
            .await;
            return Ok(());
        }
    };
    let res =
        send_animation_with_fallback(&local_path, ctx.tg_opts, &format!("zalo_gif{ext}")).await;
    clean_temp(&local_path).await;
    let sent = res?;
    msg_store().save(sent.message_id, &ctx.zalo_msg_ids, ctx.zalo_quote_data);
    println!(
        "[Zalo→TG] GIF sent: topic={} msgId={}",
        ctx.topic_id, sent.message_id
    );
    Ok(())
}

pub async fn handle_file(
    ctx: MsgDispatchCtx<'_>,
    early_dl_handle: Option<tokio::task::JoinHandle<Result<PathBuf>>>,
) -> Result<()> {
    let group_id = config::get().telegram.group_id;
    let Some(url) = ctx.media.href.clone() else {
        eprintln!("[ZaloHandler] File: no URL found in content");
        return Ok(());
    };
    let file_name = ctx
        .media
        .title
        .clone()
        .unwrap_or_else(|| format!("file_{}", Utc::now().timestamp_millis()));
    let local_path = match await_early_or_download(early_dl_handle, &url, &file_name).await {
        Ok(p) => p,
        Err(dl_err) => {
            eprintln!("[ZaloHandler] File download failed after retries: {file_name}: {dl_err}");
            let mut extra = ctx.tg_base.clone();
            extra["parse_mode"] = json!("HTML");
            let _ = tg_send_message(
                group_id,
                &format!(
                    "{}\n⚠️ <i>Không thể tải file <b>{}</b> từ Zalo (lỗi mạng). Vui lòng yêu cầu gửi lại.</i>",
                    ctx.caption,
                    escape_html(&file_name)
                ),
                extra,
            )
            .await;
            return Ok(());
        }
    };
    let safe_name = sanitize_file_name(&file_name, None);
    let res = with_local_media_fallback(
        |force_multipart| {
            let extra = ctx.tg_opts.clone();
            let lp = local_path.clone();
            let sn = safe_name.clone();
            async move {
                let input = if force_multipart || config::get().telegram.local_server.is_none() {
                    telegram_media_file_with_name(&lp, &sn, true).await
                } else {
                    telegram_media_file(&lp, false)
                };
                tg_send_document(group_id, input, extra).await
            }
        },
        "File upload",
    )
    .await;
    clean_temp(&local_path).await;
    let sent = res?;
    msg_store().save(sent.message_id, &ctx.zalo_msg_ids, ctx.zalo_quote_data);
    Ok(())
}

pub async fn handle_video(
    ctx: MsgDispatchCtx<'_>,
    early_dl_handle: Option<tokio::task::JoinHandle<Result<PathBuf>>>,
) -> Result<()> {
    let group_id = config::get().telegram.group_id;
    let Some(url) = ctx.media.href.clone() else {
        eprintln!("[ZaloHandler] Video: no URL found in content");
        return Ok(());
    };
    let local_path = match await_early_or_download(
        early_dl_handle,
        &url,
        &format!("video_{}.mp4", Utc::now().timestamp_millis()),
    )
    .await
    {
        Ok(p) => p,
        Err(dl_err) => {
            eprintln!("[ZaloHandler] Video download failed after retries: {dl_err}");
            let mut extra = ctx.tg_base.clone();
            extra["parse_mode"] = json!("HTML");
            let _ = tg_send_message(
                group_id,
                &format!(
                    "{}\n⚠️ <i>Không thể tải video từ Zalo (lỗi mạng). Vui lòng yêu cầu gửi lại.</i>",
                    ctx.caption
                ),
                extra,
            )
            .await;
            return Ok(());
        }
    };
    let res = with_local_media_fallback(
        |force_multipart| {
            let extra = ctx.tg_opts.clone();
            let lp = local_path.clone();
            async move {
                tg_send_video(group_id, telegram_media_file(&lp, force_multipart), extra).await
            }
        },
        "Video upload",
    )
    .await;
    clean_temp(&local_path).await;
    let sent = res?;
    msg_store().save(sent.message_id, &ctx.zalo_msg_ids, ctx.zalo_quote_data);
    Ok(())
}

pub async fn handle_voice(
    ctx: MsgDispatchCtx<'_>,
    early_dl_handle: Option<tokio::task::JoinHandle<Result<PathBuf>>>,
) -> Result<()> {
    let group_id = config::get().telegram.group_id;
    let Some(url) = ctx.media.href.clone() else {
        eprintln!("[ZaloHandler] Voice: no URL found in content");
        return Ok(());
    };
    let ext = ext_from_url(&url, ".m4a");
    let local_path = match await_early_or_download(
        early_dl_handle,
        &url,
        &format!("voice_{}{ext}", Utc::now().timestamp_millis()),
    )
    .await
    {
        Ok(p) => p,
        Err(dl_err) => {
            eprintln!("[ZaloHandler] Voice download failed after retries: {dl_err}");
            let mut extra = ctx.tg_base.clone();
            extra["parse_mode"] = json!("HTML");
            let _ = tg_send_message(
                group_id,
                &format!(
                    "{}\n⚠️ <i>Không thể tải tin nhắn thoại từ Zalo (lỗi mạng). Vui lòng yêu cầu gửi lại.</i>",
                    ctx.caption
                ),
                extra,
            )
            .await;
            return Ok(());
        }
    };
    let res = with_local_media_fallback(
        |force_multipart| {
            let extra = ctx.tg_opts.clone();
            let lp = local_path.clone();
            async move {
                tg_send_voice(group_id, telegram_media_file(&lp, force_multipart), extra).await
            }
        },
        "Voice upload",
    )
    .await;
    clean_temp(&local_path).await;
    let sent = res?;
    msg_store().save(sent.message_id, &ctx.zalo_msg_ids, ctx.zalo_quote_data);
    Ok(())
}

pub async fn handle_sticker(ctx: MsgDispatchCtx<'_>) -> Result<()> {
    let group_id = config::get().telegram.group_id;
    let Some(sticker_id) = value_as_i64(ctx.media.id.as_ref()).filter(|&id| id > 0) else {
        eprintln!("[ZaloHandler] Sticker: no id in content");
        return Ok(());
    };

    let send_placeholder = |reason: String| {
        let tg_base = ctx.tg_base.clone();
        let bridge_sender_name = ctx.bridge_sender_name.to_string();
        let zalo_msg_ids = ctx.zalo_msg_ids.clone();
        let zalo_quote_data = ctx.zalo_quote_data.clone();
        async move {
            let mut extra = tg_base;
            extra["parse_mode"] = json!("HTML");
            let sent = tg_send_message(
                group_id,
                &format!(
                    "{}\n🧩 <i>Sticker Zalo #{sticker_id}</i>",
                    group_caption(&bridge_sender_name)
                ),
                extra,
            )
            .await?;
            msg_store().save(sent.message_id, &zalo_msg_ids, zalo_quote_data);
            eprintln!("[ZaloHandler] Sticker #{sticker_id} forwarded as placeholder: {reason}");
            Ok::<(), anyhow::Error>(())
        }
    };

    let sticker_res: Result<()> = async {
        let mut detail: Option<Value> = ctx
            .api
            .get_stickers_detail(&[sticker_id])
            .await?
            .as_array()
            .and_then(|arr| arr.first())
            .cloned();
        let cate_id = value_as_i64(
            ctx.media
                .cate_id
                .as_ref()
                .or(ctx.media.cat_id.as_ref()),
        )
        .filter(|&id| id > 0);
        if detail.is_none() {
            if let Some(cid) = cate_id {
                if let Ok(cat_val) = ctx.api.get_sticker_category_detail(cid).await {
                    if let Some(arr) = cat_val.as_array() {
                        detail = arr
                            .iter()
                            .find(|item| value_as_i64(item.get("id")) == Some(sticker_id))
                            .cloned();
                    }
                }
            }
        }

        let Some(detail) = detail else {
            send_placeholder("sticker detail API returned no data".to_string()).await?;
            return Ok(());
        };

        let sprite_url = detail
            .get("stickerSpriteUrl")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let total_frames = value_as_u32(detail.get("totalFrames")).unwrap_or(0);
        let duration_ms = value_as_u32(detail.get("duration")).unwrap_or(100);

        if let (Some(s_url), true) = (sprite_url, total_frames > 1) {
            let fname = format!("sticker_sprite_{}.png", Utc::now().timestamp_millis());
            if let Ok(sprite_path) = download_to_temp(s_url, Some(&fname), 3).await {
                let gif_res =
                    convert_sprite_sheet_to_gif(&sprite_path, duration_ms, Some(total_frames)).await;
                if let Ok(gif_path) = gif_res {
                    let mut anim_opts = ctx.tg_base.clone();
                    anim_opts["caption"] = json!(format!(
                        "{} <i>(sticker động)</i>",
                        group_caption(ctx.bridge_sender_name)
                    ));
                    anim_opts["parse_mode"] = json!("HTML");
                    let send_res = send_animation_with_fallback(
                        &gif_path,
                        &anim_opts,
                        &format!("zalo_sticker_{sticker_id}.gif"),
                    )
                    .await;
                    clean_temp(&gif_path).await;
                    clean_temp(&sprite_path).await;
                    if let Ok(sent) = send_res {
                        msg_store().save(
                            sent.message_id,
                            &ctx.zalo_msg_ids,
                            ctx.zalo_quote_data.clone(),
                        );
                        println!(
                            "[Zalo→TG] Animated sticker sent: stickerId={sticker_id} frames={total_frames} msgId={}",
                            sent.message_id
                        );
                        return Ok(());
                    }
                } else {
                    clean_temp(&sprite_path).await;
                }
            }
        }

        let static_url = detail
            .get("stickerWebpUrl")
            .or_else(|| detail.get("stickerUrl"))
            .or_else(|| detail.get("stickerSpriteUrl"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let Some(url) = static_url else {
            send_placeholder("sticker detail has no media URL".to_string()).await?;
            return Ok(());
        };
        let ext = ext_from_url(url, ".png");
        let fname = format!("sticker_{}{ext}", Utc::now().timestamp_millis());
        let local_path = download_to_temp(url, Some(&fname), 3).await?;

        let sent = match with_local_media_fallback(
            |force_multipart| {
                let extra = ctx.tg_base.clone();
                let lp = local_path.clone();
                async move {
                    tg_send_sticker(group_id, telegram_media_file(&lp, force_multipart), extra)
                        .await
                }
            },
            "Sticker upload",
        )
        .await
        {
            Ok(m) => m,
            Err(sticker_err) => {
                eprintln!("[ZaloHandler] Native sticker #{sticker_id} rejected; sending as photo: {sticker_err}");
                match with_local_media_fallback(
                    |force_multipart| {
                        let extra = ctx.tg_opts.clone();
                        let lp = local_path.clone();
                        async move {
                            tg_send_photo(
                                group_id,
                                telegram_media_file(&lp, force_multipart),
                                extra,
                            )
                            .await
                        }
                    },
                    "Sticker photo fallback",
                )
                .await
                {
                    Ok(m) => m,
                    Err(photo_err) => {
                        eprintln!("[ZaloHandler] Sticker photo #{sticker_id} rejected; sending as document: {photo_err}");
                        let doc_name = format!("zalo_sticker_{sticker_id}{ext}");
                        with_local_media_fallback(
                            |force_multipart| {
                                let extra = ctx.tg_opts.clone();
                                let lp = local_path.clone();
                                let dn = doc_name.clone();
                                async move {
                                    let input = if force_multipart {
                                        telegram_media_file_with_name(&lp, &dn, true).await
                                    } else {
                                        telegram_media_file(&lp, false)
                                    };
                                    tg_send_document(group_id, input, extra).await
                                }
                            },
                            "Sticker document fallback",
                        )
                        .await?
                    }
                }
            }
        };
        clean_temp(&local_path).await;
        msg_store().save(
            sent.message_id,
            &ctx.zalo_msg_ids,
            ctx.zalo_quote_data.clone(),
        );
        println!(
            "[Zalo→TG] Sticker sent: stickerId={sticker_id} msgId={}",
            sent.message_id
        );
        Ok(())
    }
    .await;

    if let Err(err) = sticker_res {
        eprintln!("[ZaloHandler] Sticker fetch error: {err}");
        let _ = send_placeholder(telegram_error_description(&err)).await;
    }
    Ok(())
}
