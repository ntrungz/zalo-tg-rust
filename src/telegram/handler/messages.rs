use super::media_fwd::{
    flush_media_group, forward_single_video, forward_sticker, forward_voice_or_audio,
    notify_send_error, send_attachment,
};
use super::polls::forward_tg_poll;
use super::text::{
    build_reply_auto_mention, entities_to_zalo_styles, get_zalo_quote, len16, resolve_tg_mentions,
    slice_styles_for_chunk, split_long_text,
};
use super::{current_zalo_api, extract_send_msg_id, now_ms, save_sent_and_quote, SendingGuard};
use crate::config;
use crate::store::{media_group_store, topics, CaptionMention, MediaGroupItem, MediaGroupMeta};
use crate::telegram::api::tg;
use crate::telegram::bot::Ctx;
use crate::telegram::setup_wizard::consume_setup_text_and_advance;
use crate::util::zalo_retry::with_zalo_retry;
use crate::zalo::zca::models::{MessageContent, MessageStyle, SendMessageMention, ThreadType};
use serde_json::{json, Value};
use std::time::Duration;

pub async fn dispatch_message(ctx: &Ctx) {
    let mut error_notified = false;
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    if msg.from.as_ref().map(|u| u.is_bot).unwrap_or(false) {
        return;
    }
    if msg.chat.id != config::get().telegram.group_id {
        return;
    }
    let Some(topic_id) = msg.message_thread_id else {
        return;
    };

    // Interactive setup wizard: consume free-form env values from chat input
    if let Some(text) = msg.text.as_deref() {
        if !text.starts_with('/') {
            if let Some(from) = ctx.from() {
                let chat_id = msg.chat.id;
                let consumed =
                    consume_setup_text_and_advance(from.id, text, move |resp, opts| async move {
                        let mut merged = opts;
                        merged["message_thread_id"] = json!(topic_id);
                        let _ = tg().send_message(chat_id, &resp, merged).await;
                    });
                if consumed {
                    return;
                }
            }
        }
    }

    let Some(api) = current_zalo_api() else {
        crate::log_warn!("[TG→Zalo] currentApi is null – Zalo not connected. Ignoring message.");
        return;
    };

    let Some(entry) = topics().get_entry_by_topic(topic_id) else {
        crate::log_warn!("[TG→Zalo] No Zalo mapping for topicId={topic_id}");
        return;
    };

    let zalo_id = entry.zalo_id.clone();
    let thread_type = if entry.r#type == 1 {
        ThreadType::Group
    } else {
        ThreadType::User
    };

    // ── Text message ─────────────────────────────────────────────────────────
    if let Some(text) = msg.text.as_deref().filter(|s| !s.is_empty()) {
        if text.starts_with('/') {
            return;
        }
        let preview: String = text.chars().take(80).collect();
        crate::log_info!(
            "[TG→Zalo] sendMessage → zaloId={zalo_id} type={} text=\"{preview}\"",
            thread_type.as_u8()
        );

        let reply_to_msg_id = msg.reply_to_message.as_ref().map(|r| r.message_id);
        let zalo_quote = get_zalo_quote(reply_to_msg_id);
        let raw_mentions = resolve_tg_mentions(
            text,
            &msg.entities,
            thread_type == ThreadType::Group,
            if thread_type == ThreadType::Group {
                Some(&zalo_id)
            } else {
                None
            },
        );
        let auto_mention = build_reply_auto_mention(reply_to_msg_id, thread_type);
        let prefix_len_u16 = auto_mention.as_ref().map(|(p, _)| len16(p)).unwrap_or(0);
        let (final_text, zalo_mentions) = if let Some((prefix, first_m)) = auto_mention {
            let mut mentions = vec![first_m];
            for mut m in raw_mentions {
                m.pos += prefix_len_u16;
                mentions.push(m);
            }
            (format!("{prefix}{text}"), mentions)
        } else {
            (text.to_string(), raw_mentions)
        };
        let zalo_styles = entities_to_zalo_styles(&msg.entities, prefix_len_u16);

        let _sending = SendingGuard::new(&zalo_id);
        let chunks = split_long_text(&final_text);
        let mut first_result: Option<Value> = None;
        let mut chunk_offset_u16 = 0usize;

        for (ci, chunk_text) in chunks.iter().enumerate() {
            let chunk_len_u16 = len16(chunk_text);
            let chunk_mentions: Vec<SendMessageMention> = zalo_mentions
                .iter()
                .filter(|m| m.pos >= chunk_offset_u16 && m.pos < chunk_offset_u16 + chunk_len_u16)
                .map(|m| SendMessageMention {
                    pos: m.pos - chunk_offset_u16,
                    uid: m.uid.clone(),
                    len: m.len,
                })
                .collect();
            let chunk_styles =
                slice_styles_for_chunk(&zalo_styles, chunk_offset_u16, chunk_len_u16);
            let use_quote = if ci == 0 { zalo_quote.clone() } else { None };

            let content = MessageContent {
                msg: chunk_text.clone(),
                styles: chunk_styles,
                mentions: chunk_mentions,
                quote: use_quote,
                ..Default::default()
            };

            match with_zalo_retry("send_message", || {
                let c = content.clone();
                let a = api.clone();
                let zid = zalo_id.clone();
                async move { a.send_message(c, &zid, thread_type).await }
            })
            .await
            {
                Ok(res) => {
                    if ci == 0 {
                        first_result = Some(res);
                    }
                }
                Err(err) => {
                    notify_send_error(
                        &zalo_id,
                        thread_type,
                        topic_id,
                        "sendMessage",
                        &err,
                        &mut error_notified,
                    )
                    .await;
                    return;
                }
            }

            chunk_offset_u16 += chunk_len_u16;
            if ci + 1 < chunks.len() {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }

        if let Some(res) = first_result {
            if let Some(zalo_msg_id) = extract_send_msg_id(&res) {
                let own_uid = api.get_own_id();
                crate::log_info!(
                    "[TG→Zalo] msgStore.save for tgMsgId={} msgId={zalo_msg_id} ownUid={own_uid}",
                    msg.message_id
                );
                save_sent_and_quote(
                    msg.message_id,
                    &zalo_msg_id,
                    own_uid,
                    &zalo_id,
                    entry.r#type,
                    text,
                );
            }
        }
        return;
    }

    // ── Caption + mentions + styles helper for media messages ────────────────
    let reply_to_msg_id = msg.reply_to_message.as_ref().map(|r| r.message_id);
    let auto_mention_media = build_reply_auto_mention(reply_to_msg_id, thread_type);
    let get_caption_payload = || -> (Option<String>, Vec<SendMessageMention>, Vec<MessageStyle>) {
        let cap = msg.caption.as_deref();
        let raw_mentions = match cap {
            Some(c) => resolve_tg_mentions(
                c,
                &msg.caption_entities,
                thread_type == ThreadType::Group,
                if thread_type == ThreadType::Group {
                    Some(&zalo_id)
                } else {
                    None
                },
            ),
            None => Vec::new(),
        };
        if let Some((ref prefix, ref first_m)) = auto_mention_media {
            let prefix_len_u16 = len16(prefix);
            let mut cap_mentions = vec![first_m.clone()];
            for mut m in raw_mentions {
                m.pos += prefix_len_u16;
                cap_mentions.push(m);
            }
            let cap_styles = entities_to_zalo_styles(&msg.caption_entities, prefix_len_u16);
            let final_cap = match cap {
                Some(c) => format!("{prefix}{c}"),
                None => prefix.trim_end().to_string(),
            };
            (Some(final_cap), cap_mentions, cap_styles)
        } else {
            let cap_styles = entities_to_zalo_styles(&msg.caption_entities, 0);
            (cap.map(|s| s.to_string()), raw_mentions, cap_styles)
        }
    };

    // ── Photo (single or media group) ────────────────────────────────────────
    if let Some(photo) = msg.photo.last() {
        let (cap, cap_mentions, cap_styles) = get_caption_payload();
        if let Some(mg_id) = msg.media_group_id.clone() {
            let item = MediaGroupItem {
                file_id: photo.file_id.clone(),
                fname: "photo.jpg".to_string(),
                file_size: photo.file_size,
                caption: cap,
                caption_mentions: cap_mentions
                    .into_iter()
                    .map(|m| CaptionMention {
                        pos: m.pos,
                        uid: m.uid,
                        len: m.len,
                    })
                    .collect(),
                tg_msg_id: Some(msg.message_id),
                is_video: false,
                video_width: None,
                video_height: None,
                video_duration: None,
            };
            let meta = MediaGroupMeta {
                topic_id,
                zalo_id: zalo_id.clone(),
                thread_type: entry.r#type,
                reply_to_msg_id,
            };
            let api_clone = api.clone();
            media_group_store().add(mg_id, item, meta, move |items, meta| async move {
                flush_media_group(api_clone, items, meta).await;
            });
            return;
        }
        send_attachment(
            ctx,
            msg,
            &api,
            &zalo_id,
            thread_type,
            entry.r#type,
            topic_id,
            &photo.file_id,
            "photo.jpg",
            photo.file_size,
            cap.as_deref(),
            &cap_mentions,
            &cap_styles,
            false,
            &mut error_notified,
        )
        .await;
        return;
    }

    // ── Animation / GIF ──────────────────────────────────────────────────────
    if let Some(anim) = msg.animation.as_ref() {
        let fname = anim
            .file_name
            .clone()
            .unwrap_or_else(|| "animation.gif".to_string());
        let (cap, cap_mentions, cap_styles) = get_caption_payload();
        send_attachment(
            ctx,
            msg,
            &api,
            &zalo_id,
            thread_type,
            entry.r#type,
            topic_id,
            &anim.file_id,
            &fname,
            anim.file_size,
            cap.as_deref(),
            &cap_mentions,
            &cap_styles,
            false,
            &mut error_notified,
        )
        .await;
        return;
    }

    // ── Document / file ──────────────────────────────────────────────────────
    if let Some(doc) = msg.document.as_ref() {
        let fname = doc
            .file_name
            .clone()
            .unwrap_or_else(|| format!("file_{}.bin", now_ms()));
        let (cap, cap_mentions, cap_styles) = get_caption_payload();
        send_attachment(
            ctx,
            msg,
            &api,
            &zalo_id,
            thread_type,
            entry.r#type,
            topic_id,
            &doc.file_id,
            &fname,
            doc.file_size,
            cap.as_deref(),
            &cap_mentions,
            &cap_styles,
            true,
            &mut error_notified,
        )
        .await;
        return;
    }

    // ── Audio & Voice (convert_to_m4a + upload_attachment + send_voice) ──────
    if let Some(aud) = msg.audio.as_ref() {
        let fname = aud
            .file_name
            .clone()
            .unwrap_or_else(|| format!("audio_{}.mp3", now_ms()));
        let (cap, cap_mentions, cap_styles) = get_caption_payload();
        forward_voice_or_audio(
            ctx,
            msg,
            &api,
            &zalo_id,
            thread_type,
            entry.r#type,
            topic_id,
            &aud.file_id,
            &fname,
            aud.file_size,
            cap.as_deref(),
            &cap_mentions,
            &cap_styles,
            &mut error_notified,
        )
        .await;
        return;
    }

    if let Some(voice) = msg.voice.as_ref() {
        let fname = format!("voice_{}.ogg", now_ms());
        forward_voice_or_audio(
            ctx,
            msg,
            &api,
            &zalo_id,
            thread_type,
            entry.r#type,
            topic_id,
            &voice.file_id,
            &fname,
            voice.file_size,
            None,
            &[],
            &[],
            &mut error_notified,
        )
        .await;
        return;
    }

    // ── Video (single or media group) ────────────────────────────────────────
    if let Some(vid) = msg.video.as_ref() {
        let fname = vid
            .file_name
            .as_deref()
            .filter(|s| s.ends_with(".mp4"))
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("video_{}.mp4", now_ms()));
        let (cap, cap_mentions, cap_styles) = get_caption_payload();

        if let Some(mg_id) = msg.media_group_id.clone() {
            let item = MediaGroupItem {
                file_id: vid.file_id.clone(),
                fname,
                file_size: vid.file_size,
                caption: cap,
                caption_mentions: cap_mentions
                    .into_iter()
                    .map(|m| CaptionMention {
                        pos: m.pos,
                        uid: m.uid,
                        len: m.len,
                    })
                    .collect(),
                tg_msg_id: Some(msg.message_id),
                is_video: true,
                video_width: Some(vid.width),
                video_height: Some(vid.height),
                video_duration: Some(vid.duration),
            };
            let meta = MediaGroupMeta {
                topic_id,
                zalo_id: zalo_id.clone(),
                thread_type: entry.r#type,
                reply_to_msg_id,
            };
            let api_clone = api.clone();
            media_group_store().add(mg_id, item, meta, move |items, meta| async move {
                flush_media_group(api_clone, items, meta).await;
            });
            return;
        }

        forward_single_video(
            ctx,
            msg,
            &api,
            &zalo_id,
            thread_type,
            entry.r#type,
            topic_id,
            &vid.file_id,
            &fname,
            vid.file_size,
            vid.width,
            vid.height,
            vid.duration,
            cap.as_deref(),
            &cap_mentions,
            &cap_styles,
            &mut error_notified,
        )
        .await;
        return;
    }

    // ── Video Note ───────────────────────────────────────────────────────────
    if let Some(vn) = msg.video_note.as_ref() {
        let fname = format!("videonote_{}.mp4", now_ms());
        forward_single_video(
            ctx,
            msg,
            &api,
            &zalo_id,
            thread_type,
            entry.r#type,
            topic_id,
            &vn.file_id,
            &fname,
            vn.file_size,
            vn.length,
            vn.length,
            vn.duration,
            None,
            &[],
            &[],
            &mut error_notified,
        )
        .await;
        return;
    }

    // ── Sticker ──────────────────────────────────────────────────────────────
    if msg.sticker.is_some() {
        forward_sticker(
            ctx,
            msg,
            &api,
            &zalo_id,
            thread_type,
            entry.r#type,
            topic_id,
            &mut error_notified,
        )
        .await;
        return;
    }

    // ── Poll ─────────────────────────────────────────────────────────────────
    if let Some(tg_poll) = msg.poll.as_ref() {
        forward_tg_poll(ctx, msg, tg_poll, &api, &zalo_id, entry.r#type, topic_id).await;
        return;
    }

    // ── Location ─────────────────────────────────────────────────────────────
    if let Some(loc) = msg.location.as_ref() {
        let maps_url = format!(
            "https://www.google.com/maps?q={},{}",
            loc.latitude, loc.longitude
        );
        let location_label = match msg.venue.as_ref().filter(|v| !v.title.is_empty()) {
            Some(venue) => {
                if venue.address.is_empty() {
                    format!("📍 {}\n{maps_url}", venue.title)
                } else {
                    format!("📍 {} — {}\n{maps_url}", venue.title, venue.address)
                }
            }
            None => format!("📍 {maps_url}"),
        };
        let _sending = SendingGuard::new(&zalo_id);
        let content = MessageContent {
            msg: location_label.clone(),
            ..Default::default()
        };
        match with_zalo_retry("send_location", || {
            let c = content.clone();
            let a = api.clone();
            let zid = zalo_id.clone();
            async move { a.send_message(c, &zid, thread_type).await }
        })
        .await
        {
            Ok(result) => {
                if let Some(zalo_msg_id) = extract_send_msg_id(&result) {
                    save_sent_and_quote(
                        msg.message_id,
                        &zalo_msg_id,
                        api.get_own_id(),
                        &zalo_id,
                        entry.r#type,
                        &location_label,
                    );
                }
                crate::log_info!(
                    "[TG→Zalo] Location sent: {},{}",
                    loc.latitude,
                    loc.longitude
                );
            }
            Err(err) => {
                crate::log_error!("[TG→Zalo] Location send error: {err}");
            }
        }
        return;
    }

    // ── Contact ──────────────────────────────────────────────────────────────
    if let Some(contact) = msg.contact.as_ref() {
        let full_name = match contact.last_name.as_deref().filter(|s| !s.is_empty()) {
            Some(last) => format!("{} {last}", contact.first_name),
            None => contact.first_name.clone(),
        };
        let label = format!("👤 {full_name} — {}", contact.phone_number);
        let _sending = SendingGuard::new(&zalo_id);
        let content = MessageContent {
            msg: label.clone(),
            ..Default::default()
        };
        match with_zalo_retry("send_contact", || {
            let c = content.clone();
            let a = api.clone();
            let zid = zalo_id.clone();
            async move { a.send_message(c, &zid, thread_type).await }
        })
        .await
        {
            Ok(result) => {
                if let Some(zalo_msg_id) = extract_send_msg_id(&result) {
                    save_sent_and_quote(
                        msg.message_id,
                        &zalo_msg_id,
                        api.get_own_id(),
                        &zalo_id,
                        entry.r#type,
                        &label,
                    );
                }
            }
            Err(err) => {
                notify_send_error(
                    &zalo_id,
                    thread_type,
                    topic_id,
                    "sendContact",
                    &err,
                    &mut error_notified,
                )
                .await;
            }
        }
    }
}
