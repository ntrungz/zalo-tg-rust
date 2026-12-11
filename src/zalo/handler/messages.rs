use crate::config;
use crate::store::{
    alias_cache, friends_cache, msg_store, sent_msg_store, topics, user_cache, ZaloQuoteData,
};
use crate::telegram::api::InputFile;
use crate::telegram::types::Message;
use crate::util::format::{
    apply_zalo_markup_html, escape_html, format_group_msg_html, group_caption, truncate,
    ZaloMentionSpan, ZaloStyle,
};
use crate::util::media::{clean_temp, download_to_temp};
use crate::zalo::auto_reply::maybe_auto_reply;
use crate::zalo::handler::attachments::{
    handle_doodle, handle_file, handle_gif, handle_photo, handle_sticker, handle_video,
    handle_voice, MsgDispatchCtx,
};
use crate::zalo::handler::cache::{
    get_cached_group_info, get_or_create_topic, is_member_cache_loaded, is_muted_on_zalo,
    is_muted_zalo_group, is_topic_deleted_error, mark_member_cache_loaded,
    populate_group_member_cache, resolve_user_display_name,
};
use crate::zalo::handler::media::{
    generate_vietqr_png, is_download_error, parse_bank_card_html, tg_send_location,
    tg_send_message, tg_send_photo,
};
use crate::zalo::handler::polls::handle_poll_message;
use crate::zalo::types::{msg_types, ZaloMediaContent, ZaloMessage};
use crate::zalo::zca::models::{val_str, ThreadType};
use crate::zalo::zca::ZaloApi;
use anyhow::Result;
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

static IN_FLIGHT_MSG_IDS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub fn parse_content(raw: &Value) -> (Option<String>, ZaloMediaContent) {
    match raw {
        Value::String(s) => {
            if let Ok(parsed) = serde_json::from_str::<ZaloMediaContent>(s) {
                (None, parsed)
            } else {
                (Some(s.clone()), ZaloMediaContent::default())
            }
        }
        Value::Object(_) => {
            let parsed =
                serde_json::from_value::<ZaloMediaContent>(raw.clone()).unwrap_or_default();
            (None, parsed)
        }
        _ => (None, ZaloMediaContent::default()),
    }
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

pub async fn handle_zalo_message(api: &Arc<ZaloApi>, msg: ZaloMessage) {
    if let Err(err) = handle_zalo_message_inner(api, &msg).await {
        if is_topic_deleted_error(&err) {
            if let Some(stale_topic_id) =
                topics().get_topic_by_zalo(&msg.thread_id, msg.thread_type.as_u8())
            {
                eprintln!(
                    "[Zalo→TG] Topic {stale_topic_id} was deleted — removing stale mapping for {}",
                    msg.thread_id
                );
                topics().remove(stale_topic_id);
            }
        } else if is_download_error(&err) {
            eprintln!("[ZaloHandler] Media download failed after retries: {err}");
            if let Some(stale_topic_id) =
                topics().get_topic_by_zalo(&msg.thread_id, msg.thread_type.as_u8())
            {
                let group_id = config::get().telegram.group_id;
                let _ = tg_send_message(
                    group_id,
                    "⚠️ <i>Không thể tải media từ Zalo (lỗi mạng tạm thời). Vui lòng yêu cầu người gửi chia sẻ lại.</i>",
                    json!({
                        "message_thread_id": stale_topic_id,
                        "parse_mode": "HTML",
                    }),
                )
                .await;
            }
        } else {
            eprintln!("[ZaloHandler] Error: {err}");
        }
    }
}

async fn handle_zalo_message_inner(api: &Arc<ZaloApi>, msg: &ZaloMessage) -> Result<()> {
    let msg_type = msg.data.msg_type.as_deref().unwrap_or(msg_types::TEXT);

    if msg.is_self {
        let tg_id = msg_store()
            .get_tg_msg_id(&msg.data.msg_id)
            .or_else(|| {
                msg.data
                    .real_msg_id
                    .as_deref()
                    .and_then(|id| msg_store().get_tg_msg_id(id))
            })
            .or_else(|| {
                msg.data
                    .cli_msg_id
                    .as_deref()
                    .filter(|id| !id.is_empty() && *id != "0")
                    .and_then(|id| msg_store().get_tg_msg_id(id))
            });

        if let Some(tid) = tg_id {
            let (echo_text, echo_media) = parse_content(&msg.data.content);
            let echo_content = match echo_text {
                Some(t) => Value::String(t),
                None => serde_json::to_value(&echo_media).unwrap_or(Value::Null),
            };
            let best_msg_id = if !msg.data.msg_id.is_empty() {
                msg.data.msg_id.clone()
            } else {
                msg.data.real_msg_id.clone().unwrap_or_default()
            };
            msg_store().update_quote_from_echo(
                tid,
                Some(best_msg_id),
                Some(msg.data.cli_msg_id.clone().unwrap_or_default()),
                Some(msg_type.to_string()),
                Some(echo_content),
                Some(msg.data.ts.clone()),
                Some(msg.data.ttl.unwrap_or(0)),
            );
        }

        let is_echo = sent_msg_store()
            .get_by_zalo_msg_id(&msg.data.msg_id)
            .is_some()
            || sent_msg_store().is_sending_to(&msg.thread_id);
        if is_echo {
            println!("[Zalo→TG] Skip echo self message ({})", msg.data.msg_id);
            return Ok(());
        }
    }

    let primary_msg_id = &msg.data.msg_id;
    if !primary_msg_id.is_empty() {
        let already = msg_store().get_tg_msg_id(primary_msg_id).is_some()
            || IN_FLIGHT_MSG_IDS.lock().unwrap().contains(primary_msg_id);
        if already {
            println!("[Zalo→TG] Skip duplicate/reaction re-emit msgId={primary_msg_id}");
            return Ok(());
        }
        IN_FLIGHT_MSG_IDS
            .lock()
            .unwrap()
            .insert(primary_msg_id.clone());
        let id_cleanup = primary_msg_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            IN_FLIGHT_MSG_IDS.lock().unwrap().remove(&id_cleanup);
        });
    }

    let zalo_id = &msg.thread_id;
    let thread_type = msg.thread_type.as_u8();
    let own_uid = api.get_own_id();
    let sender_uid = if msg.is_self && !own_uid.is_empty() {
        own_uid.to_string()
    } else {
        msg.data.uid_from.clone()
    };
    let sender_name = if msg.is_self {
        "Bạn".to_string()
    } else {
        msg.data
            .d_name
            .clone()
            .unwrap_or_else(|| msg.data.uid_from.clone())
    };

    if config::get()
        .zalo
        .exclude_threads
        .contains(&format!("{thread_type}:{zalo_id}"))
    {
        println!("[Zalo→TG] Skip excluded thread {zalo_id} (type={thread_type})");
        return Ok(());
    }

    if msg.thread_type == ThreadType::Group && is_muted_zalo_group(api, zalo_id).await {
        println!("[Zalo→TG] Skip muted group {zalo_id}");
        return Ok(());
    }

    let silent = is_muted_on_zalo(api, zalo_id, thread_type).await;

    if thread_type == ThreadType::Group.as_u8() && !is_member_cache_loaded(zalo_id) {
        mark_member_cache_loaded(zalo_id);
        let api_c = Arc::clone(api);
        let gid = zalo_id.to_string();
        tokio::spawn(async move {
            populate_group_member_cache(&api_c, &gid).await;
        });
    }

    if !msg.is_self && msg_type == msg_types::TEXT {
        let api_c = Arc::clone(api);
        let tid = zalo_id.to_string();
        tokio::spawn(async move {
            let _ = maybe_auto_reply(&api_c, &tid, thread_type).await;
        });
    }

    let (text_opt, media) = parse_content(&msg.data.content);

    let eager_url = if matches!(
        msg_type,
        msg_types::VIDEO | msg_types::VOICE | msg_types::GIF | msg_types::FILE
    ) {
        media.href.clone()
    } else {
        None
    };
    let early_dl_handle = eager_url.map(|url| {
        let ext = ext_from_url(&url, ".bin");
        let fname = format!("dl_{}{}", Utc::now().timestamp_millis(), ext);
        tokio::spawn(async move { download_to_temp(&url, Some(&fname), 3).await })
    });

    let bridge_sender_name = if msg.is_self {
        sender_name.clone()
    } else {
        resolve_user_display_name(
            api,
            Some(&sender_uid),
            "ai đó",
            if msg.thread_type == ThreadType::Group {
                Some(zalo_id.as_str())
            } else {
                None
            },
        )
        .await
    };

    let (display_name, group_avatar_url) = if msg.thread_type == ThreadType::Group {
        let (gname, gavt) = get_cached_group_info(api, zalo_id).await;
        let name = gname
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| sender_name.clone());
        (name, gavt)
    } else {
        let real_name = resolve_user_display_name(api, Some(zalo_id), "ai đó", None).await;
        (real_name, None)
    };

    if !sender_uid.is_empty() {
        if msg.thread_type == ThreadType::Group {
            user_cache().save_for_group(&sender_uid, &bridge_sender_name, zalo_id);
        } else {
            user_cache().save(&sender_uid, &bridge_sender_name);
        }
    }

    let topic_id = get_or_create_topic(
        zalo_id,
        thread_type,
        &display_name,
        group_avatar_url.as_deref(),
        false,
    )
    .await?;

    let mut tg_reply_msg_id: Option<i64> = None;
    if let Some(quote) = &msg.data.quote {
        let mut candidate_ids = Vec::new();
        if quote.global_msg_id != 0 {
            candidate_ids.push(quote.global_msg_id.to_string());
        }
        if quote.cli_msg_id != 0 {
            candidate_ids.push(quote.cli_msg_id.to_string());
        }

        for global_id in candidate_ids {
            if tg_reply_msg_id.is_some() {
                break;
            }
            if let Some(c_tg) = msg_store().get_tg_msg_id(&global_id) {
                let q_data = msg_store().get_quote(c_tg);
                if q_data.as_ref().map_or(true, |q| q.zalo_id == *zalo_id) {
                    tg_reply_msg_id = Some(c_tg);
                    break;
                } else if let Some(q) = q_data {
                    eprintln!(
                        "[Zalo→TG] Quote msgId={global_id} maps to thread {} but current thread is {zalo_id} — ignoring stale cross-group mapping",
                        q.zalo_id
                    );
                }
            }
            if let Some(s_tg) = sent_msg_store().get_by_zalo_msg_id(&global_id) {
                let s_info = sent_msg_store().get(s_tg);
                if s_info
                    .as_ref()
                    .map_or(true, |info| info.zalo_id == *zalo_id)
                {
                    tg_reply_msg_id = Some(s_tg);
                    break;
                }
            }
        }
    }

    let mut tg_base = json!({ "message_thread_id": topic_id });
    if let Some(reply_id) = tg_reply_msg_id {
        tg_base["reply_parameters"] = json!({
            "message_id": reply_id,
            "allow_sending_without_reply": true,
        });
    }
    if silent {
        tg_base["disable_notification"] = json!(true);
    }

    let caption = group_caption(&bridge_sender_name);
    let mut tg_opts = tg_base.clone();
    tg_opts["parse_mode"] = json!("HTML");
    tg_opts["caption"] = json!(caption);

    let mut zalo_msg_ids = vec![msg.data.msg_id.clone()];
    if let Some(rid) = &msg.data.real_msg_id {
        if rid != &msg.data.msg_id {
            zalo_msg_ids.push(rid.clone());
        }
    }
    if let Some(cid) = &msg.data.cli_msg_id {
        if cid != &msg.data.msg_id {
            zalo_msg_ids.push(cid.clone());
        }
    }

    let quote_content = match &text_opt {
        Some(_) => msg.data.content.clone(),
        None => serde_json::to_value(&media).unwrap_or_else(|_| json!({})),
    };
    let zalo_quote_data = ZaloQuoteData {
        msg_id: msg.data.msg_id.clone(),
        cli_msg_id: msg.data.cli_msg_id.clone().unwrap_or_default(),
        uid_from: sender_uid.clone(),
        ts: msg.data.ts.clone(),
        msg_type: msg_type.to_string(),
        content: quote_content,
        ttl: msg.data.ttl.unwrap_or(0),
        zalo_id: zalo_id.clone(),
        thread_type,
    };

    let group_id = config::get().telegram.group_id;

    // ── 1. Plain text / rich text ─────────────────────────────────────────
    if msg_type == msg_types::TEXT || text_opt.is_some() {
        let mut body = text_opt
            .clone()
            .unwrap_or_else(|| msg.data.content.as_str().unwrap_or("").to_string());
        if body.is_empty() {
            body = media.title.clone().unwrap_or_default();
        }
        if body.trim().is_empty() {
            return Ok(());
        }

        let mut styles: Option<Vec<ZaloStyle>> = None;
        let text_props_str = msg
            .data
            .extra
            .get("textProperties")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        for raw_props in [text_props_str.as_deref(), media.params.as_deref()]
            .into_iter()
            .flatten()
        {
            if raw_props.is_empty() {
                continue;
            }
            if let Ok(parsed) = serde_json::from_str::<Value>(raw_props) {
                if let Some(arr) = parsed.get("styles").and_then(|v| v.as_array()) {
                    let parsed_styles: Vec<ZaloStyle> = arr
                        .iter()
                        .filter_map(|s| {
                            Some(ZaloStyle {
                                start: s.get("start")?.as_u64()? as usize,
                                len: s.get("len")?.as_u64()? as usize,
                                st: s.get("st")?.as_str()?.to_string(),
                            })
                        })
                        .collect();
                    if !parsed_styles.is_empty() {
                        styles = Some(parsed_styles);
                        break;
                    }
                }
            }
        }

        let safe_body = truncate(&body, 4096);
        let safe_len16 = safe_body.encode_utf16().count();
        let safe_styles: Option<Vec<ZaloStyle>> = styles.map(|list| {
            list.into_iter()
                .filter(|s| s.start < safe_len16)
                .map(|s| ZaloStyle {
                    start: s.start,
                    len: s.len.min(safe_len16 - s.start),
                    st: s.st,
                })
                .collect()
        });
        let safe_mentions: Option<Vec<ZaloMentionSpan>> = msg.data.mentions.as_ref().map(|list| {
            list.iter()
                .filter(|m| m.pos < safe_len16)
                .map(|m| {
                    let len = m.len.min(safe_len16 - m.pos);
                    let contact_name = if m.r#type == 0 {
                        let f = friends_cache().get(&m.uid);
                        f.as_ref()
                            .and_then(|fr| fr.alias.as_deref())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                f.as_ref()
                                    .map(|fr| fr.display_name.trim().to_string())
                                    .filter(|s| !s.is_empty())
                            })
                            .or_else(|| {
                                alias_cache()
                                    .get(&m.uid)
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                            })
                    } else {
                        None
                    };
                    ZaloMentionSpan {
                        pos: m.pos,
                        len,
                        r#type: m.r#type,
                        label: contact_name.map(|n| format!("@{n}")),
                    }
                })
                .collect()
        });

        let has_mentions = safe_mentions.as_ref().map_or(false, |m| !m.is_empty());
        let has_styles = safe_styles.as_ref().map_or(false, |s| !s.is_empty());
        let body_html = if has_mentions || has_styles {
            apply_zalo_markup_html(&safe_body, safe_mentions.as_deref(), safe_styles.as_deref())
        } else {
            escape_html(&safe_body)
        };
        let tg_text = format_group_msg_html(&bridge_sender_name, &body_html);
        let mut extra = tg_base.clone();
        extra["parse_mode"] = json!("HTML");
        let sent = tg_send_message(group_id, &tg_text, extra).await?;
        msg_store().save(sent.message_id, &zalo_msg_ids, zalo_quote_data);
        return Ok(());
    }

    let ctx = MsgDispatchCtx {
        api,
        msg,
        media: &media,
        zalo_id,
        thread_type,
        topic_id,
        sender_uid: &sender_uid,
        bridge_sender_name: &bridge_sender_name,
        caption: &caption,
        tg_base: &tg_base,
        tg_opts: &tg_opts,
        zalo_msg_ids: zalo_msg_ids.clone(),
        zalo_quote_data: zalo_quote_data.clone(),
    };

    match msg_type {
        msg_types::PHOTO => return handle_photo(ctx).await,
        msg_types::DOODLE => return handle_doodle(ctx).await,
        msg_types::GIF => return handle_gif(ctx, early_dl_handle).await,
        msg_types::FILE => return handle_file(ctx, early_dl_handle).await,
        msg_types::VIDEO => return handle_video(ctx, early_dl_handle).await,
        msg_types::VOICE => return handle_voice(ctx, early_dl_handle).await,
        msg_types::STICKER => return handle_sticker(ctx).await,
        _ => {}
    }

    // ── 8. Link (chat.recommended) ────────────────────────────────────────
    if msg_type == msg_types::LINK {
        if media.action.as_deref() == Some("recommened.misscall") {
            let params: Value = media
                .params
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_else(|| json!({}));
            let calltype = params.get("calltype").and_then(|v| v.as_i64()).unwrap_or(0);
            let call_text = if calltype == 1 {
                "📹 cuộc gọi video nhỡ"
            } else {
                "📞 cuộc gọi thoại nhỡ"
            };
            let sent = tg_send_message(group_id, call_text, tg_base).await?;
            msg_store().save(sent.message_id, &zalo_msg_ids, zalo_quote_data);
            return Ok(());
        }
        let href = media
            .href
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                media
                    .extra
                    .get("src")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .or_else(|| {
                media
                    .extra
                    .get("msg")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_default();
        let title = media
            .title
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                media
                    .extra
                    .get("desc")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| href.clone());
        if href.is_empty() {
            eprintln!("[ZaloHandler] Link: no URL found in content");
            return Ok(());
        }
        let link_text = format!(
            "{}\n<a href=\"{href}\">{}</a>",
            group_caption(&bridge_sender_name),
            escape_html(&title)
        );
        let mut extra = tg_base;
        extra["parse_mode"] = json!("HTML");
        extra["link_preview_options"] = json!({ "is_disabled": false });
        let sent = tg_send_message(group_id, &link_text, extra).await?;
        msg_store().save(sent.message_id, &zalo_msg_ids, zalo_quote_data);
        return Ok(());
    }

    // ── 9. Web content (bank card, mini app, etc.) ────────────────────────
    if msg_type == msg_types::WEBCONTENT {
        if media.action.as_deref() == Some("zinstant.bankcard") {
            if let Some(params_str) = media.params.as_deref() {
                let bank_res: Result<Option<Message>> = async {
                    let parsed: Value = serde_json::from_str(params_str)?;
                    let data_url = parsed
                        .pointer("/pcItem/data_url")
                        .or_else(|| parsed.pointer("/item/data_url"))
                        .and_then(|v| v.as_str());
                    let Some(du) = data_url else {
                        return Ok(None);
                    };
                    let html = reqwest::get(format!("{du}?data=html"))
                        .await?
                        .text()
                        .await?;
                    let Some(info) = parse_bank_card_html(&html) else {
                        return Ok(None);
                    };
                    let qr_png = generate_vietqr_png(&info.vietqr)?;
                    let mut cap = String::from("🏦 <b>Tài khoản ngân hàng</b>");
                    if !info.bank_name.is_empty() {
                        cap.push_str(&format!("\nNgân hàng: <b>{}</b>", info.bank_name));
                    }
                    if !info.account_number.is_empty() {
                        cap.push_str(&format!("\nSTK: <code>{}</code>", info.account_number));
                    }
                    if let Some(holder) = &info.holder_name {
                        cap.push_str(&format!("\nChủ TK: <b>{holder}</b>"));
                    }
                    let full_caption = format!("{}\n{cap}", group_caption(&bridge_sender_name));
                    let mut extra = tg_base.clone();
                    extra["caption"] = json!(full_caption);
                    extra["parse_mode"] = json!("HTML");
                    let sent = tg_send_photo(
                        group_id,
                        InputFile::Bytes {
                            name: "vietqr.png".to_string(),
                            data: qr_png,
                        },
                        extra,
                    )
                    .await?;
                    Ok(Some(sent))
                }
                .await;
                match bank_res {
                    Ok(Some(sent)) => {
                        msg_store().save(sent.message_id, &zalo_msg_ids, zalo_quote_data);
                        return Ok(());
                    }
                    Ok(None) => {}
                    Err(err) => eprintln!("[ZaloHandler] bankcard parse error: {err}"),
                }
            }
        }

        let mut label = media.title.clone().unwrap_or_default();
        if let Some(params_str) = media.params.as_deref() {
            if let Ok(p) = serde_json::from_str::<Value>(params_str) {
                let vi = p
                    .pointer("/customMsg/msg/vi")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                let en = p
                    .pointer("/customMsg/msg/en")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                if let Some(v) = vi.or(en) {
                    label = v.to_string();
                }
            }
        }
        if label.is_empty() {
            label = "[Nội dung web]".to_string();
        }
        let icon = match media.action.as_deref().unwrap_or("") {
            "zinstant.bankcard" => "🏦",
            "zinstant.transfer" => "💸",
            "zinstant.invoice" => "🧾",
            "zinstant.qr" => "📷",
            _ => "📋",
        };
        let text = format!("{}\n{icon} {label}", group_caption(&bridge_sender_name));
        let mut extra = tg_base;
        extra["parse_mode"] = json!("HTML");
        let sent = tg_send_message(group_id, &text, extra).await?;
        msg_store().save(sent.message_id, &zalo_msg_ids, zalo_quote_data);
        return Ok(());
    }

    // ── 10. Location ──────────────────────────────────────────────────────
    if msg_type == msg_types::LOCATION {
        let params: Value = media
            .params
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| json!({}));
        let lat = params.get("latitude").and_then(|v| v.as_f64());
        let lng = params.get("longitude").and_then(|v| v.as_f64());
        if let (Some(lat), Some(lng)) = (lat, lng) {
            let sent = tg_send_location(group_id, lat, lng, tg_base.clone()).await?;
            let mut extra = tg_base;
            extra["parse_mode"] = json!("HTML");
            let _ = tg_send_message(
                group_id,
                &format!("{}📍 Vị trí", group_caption(&bridge_sender_name)),
                extra,
            )
            .await;
            msg_store().save(sent.message_id, &zalo_msg_ids, zalo_quote_data);
        } else {
            let maps_url = media.href.as_deref().unwrap_or("#");
            let text = format!(
                "{}\n📍 <a href=\"{maps_url}\">Vị trí</a>",
                group_caption(&bridge_sender_name)
            );
            let mut extra = tg_base;
            extra["parse_mode"] = json!("HTML");
            let sent = tg_send_message(group_id, &text, extra).await?;
            msg_store().save(sent.message_id, &zalo_msg_ids, zalo_quote_data);
        }
        return Ok(());
    }

    // ── 11. Poll ──────────────────────────────────────────────────────────
    if msg_type == msg_types::POLL {
        return handle_poll_message(
            api,
            &media,
            zalo_id,
            thread_type,
            topic_id,
            &bridge_sender_name,
            silent,
            &tg_base,
            &zalo_msg_ids,
            &zalo_quote_data,
        )
        .await;
    }

    // ── 12. Contact card ──────────────────────────────────────────────────
    let contact_uid = msg
        .data
        .content
        .as_object()
        .and_then(|o| o.get("contactUid"))
        .or(media.contact_uid.as_ref())
        .map(val_str)
        .filter(|s| !s.is_empty());
    if contact_uid.is_some() || msg_type == msg_types::CONTACT {
        let uid = contact_uid.unwrap_or_default();
        let mut contact_name = user_cache().get_name(&uid).unwrap_or_else(|| uid.clone());
        if !uid.is_empty() && contact_name == uid {
            if let Ok(resp) = api.get_user_info(&[uid.clone()]).await {
                let uid_key = if uid.contains('_') {
                    uid.clone()
                } else {
                    format!("{uid}_0")
                };
                if let Some(dn) = resp
                    .get("changed_profiles")
                    .and_then(|m| m.get(&uid_key))
                    .and_then(|p| p.get("displayName"))
                    .and_then(|v| v.as_str())
                {
                    contact_name = dn.to_string();
                    user_cache().save(&uid, &contact_name);
                }
            }
        }
        let qr_url = msg
            .data
            .content
            .as_object()
            .and_then(|o| o.get("qrCodeUrl"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| media.qr_code_url.clone());
        let body = format!(
            "👤 <b>Danh thiếp</b>\nTên: <b>{}</b>\nZalo ID: <code>{uid}</code>",
            escape_html(&contact_name)
        );
        let full_text = if msg.thread_type == ThreadType::Group {
            format!("{}\n{body}", group_caption(&bridge_sender_name))
        } else {
            body
        };

        let mut extra = tg_base.clone();
        extra["parse_mode"] = json!("HTML");
        if let Some(qurl) = qr_url.filter(|s| !s.is_empty()) {
            let fname = format!("qr_{}.jpg", Utc::now().timestamp_millis());
            if let Ok(lp) = download_to_temp(&qurl, Some(&fname), 3).await {
                let mut photo_extra = extra.clone();
                photo_extra["caption"] = json!(full_text);
                let send_res =
                    tg_send_photo(group_id, InputFile::Path(lp.clone()), photo_extra).await;
                clean_temp(&lp).await;
                if let Ok(sent) = send_res {
                    msg_store().save(sent.message_id, &zalo_msg_ids, zalo_quote_data);
                    return Ok(());
                }
            }
        }
        let sent = tg_send_message(group_id, &full_text, extra).await?;
        msg_store().save(sent.message_id, &zalo_msg_ids, zalo_quote_data);
        return Ok(());
    }

    // ── 13. E-card ────────────────────────────────────────────────────────
    if msg_type == msg_types::ECARD {
        let ecard_title = media.title.as_deref().unwrap_or("");
        let ecard_desc = media.description.as_deref().unwrap_or("");
        let ecard_notify = media
            .params
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| {
                v.get("notifyTxt")
                    .and_then(|n| n.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_default();

        let mut lines = Vec::new();
        if msg.thread_type == ThreadType::Group {
            lines.push(group_caption(&bridge_sender_name));
        }
        lines.push(format!("🎂 <b>{}</b>", escape_html(ecard_title)));
        if !ecard_desc.is_empty() && ecard_desc != ecard_title {
            lines.push(escape_html(ecard_desc));
        }
        if !ecard_notify.is_empty() {
            lines.push(format!("<i>{}</i>", escape_html(&ecard_notify)));
        }
        let ecard_caption = lines.join("\n");

        let mut extra = tg_base;
        extra["parse_mode"] = json!("HTML");
        if let Some(img_url) = media.href.as_deref().filter(|s| !s.is_empty()) {
            let fname = format!("ecard_{}.png", Utc::now().timestamp_millis());
            if let Ok(lp) = download_to_temp(img_url, Some(&fname), 3).await {
                let mut photo_extra = extra.clone();
                photo_extra["caption"] = json!(ecard_caption);
                let send_res =
                    tg_send_photo(group_id, InputFile::Path(lp.clone()), photo_extra).await;
                clean_temp(&lp).await;
                if let Ok(sent) = send_res {
                    msg_store().save(sent.message_id, &zalo_msg_ids, zalo_quote_data);
                    return Ok(());
                }
            }
        }
        let sent = tg_send_message(group_id, &ecard_caption, extra).await?;
        msg_store().save(sent.message_id, &zalo_msg_ids, zalo_quote_data);
        return Ok(());
    }

    // ── 14. Admin delete (chat.delete) ────────────────────────────────────
    if msg_type == msg_types::DELETE {
        let deleted_items: Vec<Value> = match &msg.data.content {
            Value::String(s) => serde_json::from_str(s).unwrap_or_default(),
            Value::Array(arr) => arr.clone(),
            _ => Vec::new(),
        };
        if deleted_items.is_empty() {
            return Ok(());
        }
        let del_actor_uid = &msg.data.uid_from;
        let del_actor_name =
            resolve_user_display_name(api, Some(del_actor_uid), "Admin", None).await;

        for item in &deleted_items {
            let get_nz = |k: &str| -> Option<String> {
                let v = item.get(k)?;
                if v.is_null() {
                    return None;
                }
                let s = val_str(v);
                if s.is_empty() || s == "0" {
                    None
                } else {
                    Some(s)
                }
            };
            let global_id = get_nz("globalDelMsgId");
            let client_id = get_nz("clientDelMsgId");
            let dest_id = get_nz("destId");

            let lookup = |id: Option<&str>| -> Option<i64> {
                let id = id?;
                msg_store()
                    .get_tg_msg_id(id)
                    .or_else(|| sent_msg_store().get_by_zalo_msg_id(id))
            };
            let tg_msg_id = lookup(global_id.as_deref())
                .or_else(|| lookup(client_id.as_deref()))
                .or_else(|| lookup(dest_id.as_deref()));

            let Some(tg_msg_id) = tg_msg_id else {
                println!(
                    "[ZaloHandler] chat.delete: no TG mapping — globalDelMsgId={global_id:?} clientDelMsgId={client_id:?} destId={dest_id:?}"
                );
                let _ = tg_send_message(
                    group_id,
                    &format!(
                        "<i>🗑 Admin <b>{}</b> đã xoá một tin nhắn (chưa được bridge) trên Zalo</i>",
                        escape_html(&del_actor_name)
                    ),
                    json!({
                        "message_thread_id": topic_id,
                        "parse_mode": "HTML",
                        "disable_notification": silent,
                    }),
                )
                .await;
                continue;
            };

            let _ = tg_send_message(
                group_id,
                &format!(
                    "<i>🗑 Tin nhắn này đã bị <b>{}</b> (admin) xoá trên Zalo</i>",
                    escape_html(&del_actor_name)
                ),
                json!({
                    "message_thread_id": topic_id,
                    "parse_mode": "HTML",
                    "reply_parameters": {
                        "message_id": tg_msg_id,
                        "allow_sending_without_reply": true,
                    },
                    "disable_notification": silent,
                }),
            )
            .await;
            println!(
                "[ZaloHandler] chat.delete: notified TG msg {tg_msg_id} deleted by {del_actor_name} ({del_actor_uid})"
            );
        }
        return Ok(());
    }

    // ── Fallback ──────────────────────────────────────────────────────────
    println!(
        "[ZaloHandler] Unhandled msgType=\"{msg_type}\" content={}",
        msg.data.content
    );
    let fallback = if msg.thread_type == ThreadType::Group {
        format!(
            "{}\n<i>[{msg_type}]</i>",
            group_caption(&bridge_sender_name)
        )
    } else {
        format!("<i>[{msg_type}]</i>")
    };
    let mut extra = tg_base;
    extra["parse_mode"] = json!("HTML");
    let sent = tg_send_message(group_id, &fallback, extra).await?;
    msg_store().save(sent.message_id, &zalo_msg_ids, zalo_quote_data);
    Ok(())
}
