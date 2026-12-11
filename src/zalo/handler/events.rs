use crate::config;
use crate::store::{
    is_recently_recalled, msg_store, reaction_echo_store, reaction_event_dedupe_store,
    reaction_summary_store, recall_notified_store, sent_msg_store, topics,
};
use crate::util::format::{escape_html, topic_name};
use crate::zalo::handler::cache::{invalidate_group_info_cache, resolve_user_display_name};
use crate::zalo::handler::media::{
    tg_edit_forum_topic, tg_edit_message_text, tg_send_chat_action, tg_send_message,
    tg_set_message_reaction,
};
use crate::zalo::handler::polls::handle_update_board_poll;
use crate::zalo::reaction::extract_reaction_target_msg_ids;
use crate::zalo::zca::models::{
    val_str, ThreadType, ZaloFriendEvent, ZaloGroupEvent, ZaloReaction, ZaloSeenMessage,
    ZaloTyping, ZaloUndo,
};
use crate::zalo::zca::ZaloApi;
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

const REACTION_SUMMARY_DEBOUNCE_MS: u64 = 1500;
const TYPING_THROTTLE_MS: i64 = 4000;
const SEEN_DEDUPE_MAX: usize = 2000;
const FRIEND_EVENT_REQUEST: u8 = 2;

static LAST_TYPING_FORWARDED_AT: LazyLock<Mutex<HashMap<String, i64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static SEEN_MARKED_TG_MSG_IDS: LazyLock<Mutex<HashSet<i64>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub fn map_zalo_reaction_emoji(r_icon: &str) -> &str {
    match r_icon {
        "/-heart" => "❤️",
        "/-strong" => "👍",
        ":>" => "😄",
        ":o" => "😮",
        ":-((" => "😢",
        ":-h" => "😡",
        ":-*" => "😘",
        ":')" => "😂",
        "/-shit" => "💩",
        "/-rose" => "🌹",
        "/-break" => "💔",
        "/-weak" => "👎",
        ";xx" => "🥰",
        ";-/" => "😕",
        ";-)" => "😉",
        "/-fade" => "✨",
        "/-ok" => "👌",
        "/-v" => "✌️",
        "/-thanks" => "🙏",
        "/-punch" => "👊",
        "/-no" => "🙅",
        "/-loveu" => "🤟",
        "--b" => "😞",
        ":((" => "😭",
        "x-)" => "😎",
        "_()_" => "🙏",
        "/-bd" => "🎂",
        "/-bome" => "💣",
        "/-beer" => "🍺",
        "/-li" => "☀️",
        "/-share" => "🔁",
        "/-bad" => "😤",
        "" => "❌",
        other => other,
    }
}

pub fn map_zalo_to_tg_native_reaction(r_icon: &str) -> Option<&'static str> {
    match r_icon {
        "/-heart" => Some("❤"),
        "/-strong" => Some("👍"),
        ":>" => Some("😁"),
        ":o" => Some("🤯"),
        ":-((" => Some("😢"),
        ":((" => Some("😭"),
        "--b" => Some("😢"),
        ":-h" => Some("😡"),
        ":-*" => Some("😘"),
        ";xx" => Some("🥰"),
        ":')" => Some("🤣"),
        "/-shit" => Some("💩"),
        "/-break" => Some("💔"),
        "/-weak" => Some("👎"),
        ";-/" => Some("🤔"),
        "/-ok" => Some("👌"),
        "_()_" => Some("🙏"),
        "/-thanks" => Some("🙏"),
        "/-bd" => Some("🎉"),
        "x-)" => Some("😎"),
        _ => None,
    }
}

pub async fn handle_undo(undo: &ZaloUndo) {
    let data = &undo.data;
    let global_id = data
        .pointer("/content/globalMsgId")
        .map(val_str)
        .filter(|s| !s.is_empty() && s != "0");
    let cli_id = data
        .pointer("/content/cliMsgId")
        .map(val_str)
        .filter(|s| !s.is_empty() && s != "0");
    let zalo_msg_id = global_id.or(cli_id).unwrap_or_default();

    if zalo_msg_id.is_empty() {
        println!("[ZaloHandler] Undo: could not resolve msgId, raw undo data: {data}");
        return;
    }

    if is_recently_recalled(&zalo_msg_id) {
        println!("[ZaloHandler] Undo: skip notification for recently-recalled msgId={zalo_msg_id}");
        return;
    }

    let Some(tg_msg_id) = msg_store().get_tg_msg_id(&zalo_msg_id) else {
        println!("[ZaloHandler] Undo: no TG mapping for zaloMsgId={zalo_msg_id}");
        return;
    };

    let zalo_id = if !undo.thread_id.is_empty() {
        undo.thread_id.clone()
    } else {
        val_str(data.get("idTo").unwrap_or(&Value::Null))
    };
    let thread_type = if undo.is_group {
        ThreadType::Group.as_u8()
    } else {
        ThreadType::User.as_u8()
    };
    let Some(topic_id) = topics().get_topic_by_zalo(&zalo_id, thread_type) else {
        return;
    };

    if config::get()
        .zalo
        .exclude_threads
        .contains(&format!("{thread_type}:{zalo_id}"))
    {
        println!("[ZaloHandler] Undo: skip excluded thread {zalo_id}");
        return;
    }

    if !recall_notified_store().mark_if_first(&zalo_msg_id) {
        println!(
            "[ZaloHandler] Undo: already notified for msgId={zalo_msg_id}, skipping duplicate"
        );
        return;
    }

    let group_id = config::get().telegram.group_id;
    match tg_send_message(
        group_id,
        "<i>🗑 Tin nhắn này đã bị thu hồi trên Zalo</i>",
        json!({
            "message_thread_id": topic_id,
            "parse_mode": "HTML",
            "reply_parameters": {
                "message_id": tg_msg_id,
                "allow_sending_without_reply": true,
            },
        }),
    )
    .await
    {
        Ok(_) => println!(
            "[ZaloHandler] Undo: notified recall for TG msg {tg_msg_id} (zaloMsgId={zalo_msg_id})"
        ),
        Err(err) => {
            recall_notified_store().unmark(&zalo_msg_id);
            eprintln!("[ZaloHandler] Undo error: {err}");
        }
    }
}

pub async fn handle_reaction(api: &Arc<ZaloApi>, reaction: &ZaloReaction) {
    let data = &reaction.data;
    let r_icon = data
        .pointer("/content/rIcon")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if r_icon.is_empty() {
        return;
    }
    let emoji = map_zalo_reaction_emoji(r_icon).to_string();

    let target_msg_ids = extract_reaction_target_msg_ids(data);
    if target_msg_ids.is_empty() {
        return;
    }

    let zalo_id = if !reaction.thread_id.is_empty() {
        reaction.thread_id.clone()
    } else {
        val_str(data.get("idTo").unwrap_or(&Value::Null))
    };
    if zalo_id.is_empty() {
        return;
    }

    let actor_uid = data
        .get("uidFrom")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let raw_name = data
        .get("dName")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let action_id = data
        .get("actionId")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    if reaction_event_dedupe_store().is_duplicate_zalo_inbound(
        &zalo_id,
        &target_msg_ids,
        r_icon,
        actor_uid.as_deref(),
        raw_name.as_deref(),
        action_id.as_deref(),
    ) {
        println!(
            "[ZaloHandler] Reaction: skip duplicate event {zalo_id}/{}/{r_icon} action={}",
            target_msg_ids.join("|"),
            action_id.as_deref().unwrap_or("-")
        );
        return;
    }

    if reaction.is_self
        && target_msg_ids
            .iter()
            .any(|mid| reaction_echo_store().consume(&zalo_id, mid, r_icon))
    {
        println!(
            "[ZaloHandler] Reaction: skip bridge echo for {zalo_id}/{}/{r_icon}",
            target_msg_ids.join("|")
        );
        return;
    }

    let mut tg_msg_id = None;
    for mid in &target_msg_ids {
        tg_msg_id = msg_store()
            .get_tg_msg_id(mid)
            .or_else(|| sent_msg_store().get_by_zalo_msg_id(mid));
        if tg_msg_id.is_some() {
            break;
        }
    }
    let Some(tg_msg_id) = tg_msg_id else {
        println!(
            "[ZaloHandler] Reaction: no TG mapping for target={}",
            target_msg_ids.join("|")
        );
        return;
    };

    let thread_type = if reaction.is_group {
        ThreadType::Group.as_u8()
    } else {
        ThreadType::User.as_u8()
    };
    let Some(topic_id) = topics().get_topic_by_zalo(&zalo_id, thread_type) else {
        return;
    };

    if config::get()
        .zalo
        .exclude_threads
        .contains(&format!("{thread_type}:{zalo_id}"))
    {
        println!("[ZaloHandler] Reaction: skip excluded thread {zalo_id}");
        return;
    }

    let group_id = config::get().telegram.group_id;
    if thread_type == ThreadType::User.as_u8() && config::get().zalo.dm_native_reaction {
        if let Some(tg_reaction) = map_zalo_to_tg_native_reaction(r_icon) {
            match tg_set_message_reaction(group_id, tg_msg_id, tg_reaction).await {
                Ok(_) => return,
                Err(err) => {
                    eprintln!(
                        "[ZaloHandler] Native reaction \"{tg_reaction}\" rejected, using summary reply: {err}"
                    );
                }
            }
        }
    }

    let actor_name = resolve_user_display_name(
        api,
        actor_uid.as_deref(),
        raw_name.as_deref().unwrap_or("ai đó"),
        if thread_type == ThreadType::Group.as_u8() {
            Some(zalo_id.as_str())
        } else {
            None
        },
    )
    .await;

    reaction_summary_store().upsert(tg_msg_id, &emoji, &actor_name);
    let handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(REACTION_SUMMARY_DEBOUNCE_MS)).await;
        reaction_summary_store().replace_timer(tg_msg_id, None);
        let Some(entry) = reaction_summary_store().get(tg_msg_id) else {
            return;
        };
        let text = reaction_summary_store().build_text(&entry);
        if text.is_empty() || text == entry.last_sent_text {
            return;
        }
        let res: anyhow::Result<()> = async {
            if let Some(summary_id) = entry.summary_tg_msg_id {
                tg_edit_message_text(group_id, summary_id, &text, json!({ "parse_mode": "HTML" }))
                    .await?;
                reaction_summary_store().set_last_sent_text(tg_msg_id, text);
            } else {
                let sent = tg_send_message(
                    group_id,
                    &text,
                    json!({
                        "message_thread_id": topic_id,
                        "parse_mode": "HTML",
                        "reply_parameters": {
                            "message_id": tg_msg_id,
                            "allow_sending_without_reply": true,
                        },
                    }),
                )
                .await?;
                reaction_summary_store().set_summary_msg_id(tg_msg_id, sent.message_id);
                reaction_summary_store().set_last_sent_text(tg_msg_id, text);
            }
            Ok(())
        }
        .await;

        if let Err(err) = res {
            let msg = err.to_string();
            if !msg.contains("message is not modified") {
                eprintln!("[ZaloHandler] Reaction summary update failed: {err}");
            }
        }
    });
    reaction_summary_store().replace_timer(tg_msg_id, Some(handle));
}

pub async fn handle_group_event(api: &ZaloApi, event: &ZaloGroupEvent) {
    let ev_type = if !event.r#type.is_empty() {
        event.r#type.as_str()
    } else {
        event.act.as_str()
    };
    let data = &event.data;
    let group_id = if !event.thread_id.is_empty() {
        event.thread_id.clone()
    } else {
        val_str(data.get("groupId").unwrap_or(&Value::Null))
    };
    if group_id.is_empty() {
        return;
    }

    let tg_group_id = config::get().telegram.group_id;

    if ev_type == "join_request" {
        let uids: Vec<String> = data
            .get("uids")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().map(val_str).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        if uids.is_empty() {
            return;
        }

        let mut admin_ids = Vec::new();
        let mut creator_id = String::new();
        if let Ok(full_info) = api.get_group_info(&[group_id.clone()]).await {
            if let Some(g) = full_info.get("gridInfoMap").and_then(|m| m.get(&group_id)) {
                if let Some(arr) = g.get("adminIds").and_then(|v| v.as_array()) {
                    admin_ids = arr.iter().map(val_str).collect();
                }
                if let Some(c) = g.get("creatorId") {
                    creator_id = val_str(c);
                }
            }
        }
        let own_uid = api.get_own_id().to_string();
        let is_admin =
            !own_uid.is_empty() && (admin_ids.contains(&own_uid) || creator_id == own_uid);
        if !is_admin {
            println!("[ZaloHandler] join_request group={group_id}: bot is not admin, skip");
            return;
        }

        let Some(topic_id) = topics().get_topic_by_zalo(&group_id, ThreadType::Group.as_u8())
        else {
            return;
        };
        let total_pending = data
            .get("totalPending")
            .and_then(|v| v.as_u64())
            .unwrap_or(uids.len() as u64);

        for uid in &uids {
            let mut display_name = uid.clone();
            if let Ok(resp) = api.get_user_info(&[uid.clone()]).await {
                let uid_key = if uid.contains('_') {
                    uid.clone()
                } else {
                    format!("{uid}_0")
                };
                let profile = resp
                    .get("changed_profiles")
                    .and_then(|m| m.get(&uid_key).or_else(|| m.get(uid)))
                    .or_else(|| {
                        resp.get("unchanged_profiles")
                            .and_then(|m| m.get(&uid_key).or_else(|| m.get(uid)))
                    });
                if let Some(p) = profile {
                    let n = p
                        .get("displayName")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            p.get("zaloName")
                                .and_then(|v| v.as_str())
                                .map(|s| s.trim())
                                .filter(|s| !s.is_empty())
                        });
                    if let Some(name) = n {
                        display_name = name.to_string();
                    }
                }
            }

            let text = format!(
                "🔔 <b>{}</b> (<code>{uid}</code>) muốn tham gia nhóm.\n\nTổng đang chờ duyệt: {total_pending}",
                escape_html(&display_name)
            );
            let _ = tg_send_message(
                tg_group_id,
                &text,
                json!({
                    "message_thread_id": topic_id,
                    "parse_mode": "HTML",
                    "reply_markup": {
                        "inline_keyboard": [[
                            { "text": "✅ Duyệt", "callback_data": format!("gm:approve:{group_id}:{uid}") },
                            { "text": "❌ Từ chối", "callback_data": format!("gm:reject:{group_id}:{uid}") },
                        ]]
                    }
                }),
            )
            .await;
        }
        println!(
            "[ZaloHandler] join_request group={group_id} uids={} (admin={own_uid})",
            uids.join(",")
        );
        return;
    }

    if ev_type == "update_board" || ev_type == "remove_board" {
        let raw_params = data
            .pointer("/groupTopic/params")
            .or_else(|| data.pointer("/topic/params"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Ok(params) = serde_json::from_str::<Value>(raw_params) {
            let board_type = params.get("boardType").and_then(|v| v.as_i64());
            let poll_id = params.get("pollId").and_then(|v| v.as_i64());
            if board_type == Some(3) {
                if let Some(pid) = poll_id.filter(|&p| p != 0) {
                    if let Err(err) = handle_update_board_poll(api, data, pid).await {
                        eprintln!("[ZaloHandler] GroupEvent update_board error: {err}");
                    }
                }
            }
        }
        return;
    }

    if ev_type == "update" || ev_type == "update_setting" {
        let new_name = data
            .get("groupName")
            .or_else(|| data.get("name"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .unwrap_or("");
        if !new_name.is_empty() {
            if let Some(t_id) = topics().get_topic_by_zalo(&group_id, ThreadType::Group.as_u8()) {
                let _ = tg_edit_forum_topic(
                    tg_group_id,
                    t_id,
                    &topic_name(new_name, ThreadType::Group.as_u8()),
                )
                .await;
                if let Some(mut existing) = topics().get_entry_by_topic(t_id) {
                    existing.name = new_name.to_string();
                    topics().set(existing);
                }
                invalidate_group_info_cache(&group_id);
                println!("[ZaloHandler] GroupEvent {ev_type}: group {group_id} renamed to \"{new_name}\"");
            }
        }
        return;
    }

    if !matches!(ev_type, "join" | "leave" | "remove_member" | "block_member") {
        return;
    }

    let Some(topic_id) = topics().get_topic_by_zalo(&group_id, ThreadType::Group.as_u8()) else {
        return;
    };

    let names = data
        .get("updateMembers")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|m| m.get("dName").and_then(|v| v.as_str()).unwrap_or("?"))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();

    let notif_text = match ev_type {
        "join" => format!("➕ <b>{}</b> đã tham gia nhóm", escape_html(&names)),
        "leave" => format!("➖ <b>{}</b> đã rời nhóm", escape_html(&names)),
        "remove_member" => format!("🚫 <b>{}</b> đã bị xóa khỏi nhóm", escape_html(&names)),
        "block_member" => format!("🔒 <b>{}</b> đã bị chặn khỏi nhóm", escape_html(&names)),
        _ => String::new(),
    };
    if notif_text.is_empty() {
        return;
    }

    if let Err(err) = tg_send_message(
        tg_group_id,
        &format!("<i>{notif_text}</i>"),
        json!({
            "message_thread_id": topic_id,
            "parse_mode": "HTML",
        }),
    )
    .await
    {
        eprintln!("[ZaloHandler] GroupEvent error: {err}");
    } else {
        println!("[ZaloHandler] GroupEvent type={ev_type} group={group_id}");
    }
}

pub async fn handle_friend_event(api: &ZaloApi, evt: &ZaloFriendEvent) {
    if evt.r#type != FRIEND_EVENT_REQUEST || evt.is_self {
        return;
    }
    let from_uid = evt
        .data
        .get("fromUid")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    if from_uid.is_empty() {
        return;
    }

    let mut display_name = from_uid.to_string();
    if let Ok(resp) = api.get_user_info(&[from_uid.to_string()]).await {
        let uid_key = if from_uid.contains('_') {
            from_uid.to_string()
        } else {
            format!("{from_uid}_0")
        };
        let profile = resp
            .get("changed_profiles")
            .and_then(|m| m.get(&uid_key).or_else(|| m.get(from_uid)))
            .or_else(|| {
                resp.get("unchanged_profiles")
                    .and_then(|m| m.get(&uid_key).or_else(|| m.get(from_uid)))
            });
        if let Some(p) = profile {
            let n = p
                .get("displayName")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    p.get("zaloName")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                });
            if let Some(name) = n {
                display_name = name.to_string();
            }
        }
    }

    let msg_text = evt
        .data
        .get("message")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let body = match msg_text {
        Some(m) => format!(
            "👤 <b>{}</b> muốn kết bạn với bạn qua Zalo!\n💬 <i>{}</i>",
            escape_html(&display_name),
            escape_html(m)
        ),
        None => format!(
            "👤 <b>{}</b> muốn kết bạn với bạn qua Zalo!",
            escape_html(&display_name)
        ),
    };

    let group_id = config::get().telegram.group_id;
    if let Err(err) = tg_send_message(
        group_id,
        &body,
        json!({
            "parse_mode": "HTML",
            "reply_markup": {
                "inline_keyboard": [[
                    { "text": "✅ Chấp nhận", "callback_data": format!("fr:accept:{from_uid}") },
                    { "text": "❌ Từ chối", "callback_data": format!("fr:reject:{from_uid}") },
                ]]
            }
        }),
    )
    .await
    {
        eprintln!("[ZaloHandler] FriendEvent error: {err}");
    } else {
        println!("[ZaloHandler] FriendEvent REQUEST from {from_uid} ({display_name})");
    }
}

pub async fn handle_typing(typing: &ZaloTyping) {
    let zalo_id = if !typing.thread_id.is_empty() {
        typing.thread_id.clone()
    } else {
        typing
            .data
            .get("gid")
            .or_else(|| typing.data.get("uid"))
            .map(val_str)
            .unwrap_or_default()
    };
    if zalo_id.is_empty() {
        return;
    }

    let has_gid = typing
        .data
        .get("gid")
        .map(|v| !v.is_null() && !val_str(v).is_empty())
        .unwrap_or(false);
    let thread_type = if typing.r#type == ThreadType::Group || has_gid {
        ThreadType::Group.as_u8()
    } else {
        ThreadType::User.as_u8()
    };

    let Some(topic_id) = topics().get_topic_by_zalo(&zalo_id, thread_type) else {
        return;
    };

    let now = Utc::now().timestamp_millis();
    {
        let mut map = LAST_TYPING_FORWARDED_AT.lock().unwrap();
        if let Some(&prev) = map.get(&zalo_id) {
            if now - prev < TYPING_THROTTLE_MS {
                return;
            }
        }
        map.insert(zalo_id, now);
    }

    let group_id = config::get().telegram.group_id;
    if let Err(err) = tg_send_chat_action(group_id, topic_id, "typing").await {
        eprintln!("[ZaloHandler] Typing error: {err}");
    }
}

pub async fn handle_seen_messages(messages: &[ZaloSeenMessage]) {
    if messages.is_empty() {
        return;
    }
    let group_id = config::get().telegram.group_id;
    for m in messages {
        let candidates = [m.data.get("msgId"), m.data.get("realMsgId")];
        let mut tg_msg_id = None;
        for c in candidates.into_iter().flatten() {
            let id = val_str(c);
            let trimmed = id.trim();
            if trimmed.is_empty() || trimmed == "0" {
                continue;
            }
            tg_msg_id = sent_msg_store()
                .get_by_zalo_msg_id(trimmed)
                .or_else(|| msg_store().get_tg_msg_id(trimmed));
            if tg_msg_id.is_some() {
                break;
            }
        }
        let Some(tg_msg_id) = tg_msg_id else {
            continue;
        };

        {
            let mut set = SEEN_MARKED_TG_MSG_IDS.lock().unwrap();
            if set.contains(&tg_msg_id) {
                continue;
            }
            if set.len() >= SEEN_DEDUPE_MAX {
                set.clear();
            }
            set.insert(tg_msg_id);
        }

        if let Err(err) = tg_set_message_reaction(group_id, tg_msg_id, "👀").await {
            eprintln!("[ZaloHandler] Seen error: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_zalo_reaction_icons_to_display_emoji() {
        assert_eq!(map_zalo_reaction_emoji("/-heart"), "❤️");
        assert_eq!(map_zalo_reaction_emoji("/-strong"), "👍");
        assert_eq!(map_zalo_reaction_emoji(":>"), "😄");
        assert_eq!(map_zalo_reaction_emoji(":o"), "😮");
        assert_eq!(map_zalo_reaction_emoji(":-(("), "😢");
        assert_eq!(map_zalo_reaction_emoji(":-h"), "😡");
        assert_eq!(map_zalo_reaction_emoji(":-*"), "😘");
        assert_eq!(map_zalo_reaction_emoji(":')"), "😂");
        assert_eq!(map_zalo_reaction_emoji("/-shit"), "💩");
        assert_eq!(map_zalo_reaction_emoji("/-rose"), "🌹");
        assert_eq!(map_zalo_reaction_emoji("/-break"), "💔");
        assert_eq!(map_zalo_reaction_emoji("/-weak"), "👎");
        assert_eq!(map_zalo_reaction_emoji(";xx"), "🥰");
        assert_eq!(map_zalo_reaction_emoji(";-/"), "😕");
        assert_eq!(map_zalo_reaction_emoji(";-)"), "😉");
        assert_eq!(map_zalo_reaction_emoji("/-fade"), "✨");
        assert_eq!(map_zalo_reaction_emoji("/-ok"), "👌");
        assert_eq!(map_zalo_reaction_emoji("/-v"), "✌️");
        assert_eq!(map_zalo_reaction_emoji("/-thanks"), "🙏");
        assert_eq!(map_zalo_reaction_emoji("/-punch"), "👊");
        assert_eq!(map_zalo_reaction_emoji("/-no"), "🙅");
        assert_eq!(map_zalo_reaction_emoji("/-loveu"), "🤟");
        assert_eq!(map_zalo_reaction_emoji("--b"), "😞");
        assert_eq!(map_zalo_reaction_emoji(":(("), "😭");
        assert_eq!(map_zalo_reaction_emoji("x-)"), "😎");
        assert_eq!(map_zalo_reaction_emoji("_()_"), "🙏");
        assert_eq!(map_zalo_reaction_emoji("/-bd"), "🎂");
        assert_eq!(map_zalo_reaction_emoji("/-bome"), "💣");
        assert_eq!(map_zalo_reaction_emoji("/-beer"), "🍺");
        assert_eq!(map_zalo_reaction_emoji("/-li"), "☀️");
        assert_eq!(map_zalo_reaction_emoji("/-share"), "🔁");
        assert_eq!(map_zalo_reaction_emoji("/-bad"), "😤");
        assert_eq!(map_zalo_reaction_emoji(""), "❌");
        assert_eq!(map_zalo_reaction_emoji("unknown-icon"), "unknown-icon");
    }

    #[test]
    fn maps_zalo_icons_to_telegram_native_reactions() {
        assert_eq!(map_zalo_to_tg_native_reaction("/-heart"), Some("❤"));
        assert_eq!(map_zalo_to_tg_native_reaction("/-strong"), Some("👍"));
        assert_eq!(map_zalo_to_tg_native_reaction(":>"), Some("😁"));
        assert_eq!(map_zalo_to_tg_native_reaction(":o"), Some("🤯"));
        assert_eq!(map_zalo_to_tg_native_reaction(":-(("), Some("😢"));
        assert_eq!(map_zalo_to_tg_native_reaction(":(("), Some("😭"));
        assert_eq!(map_zalo_to_tg_native_reaction("/-bd"), Some("🎉"));
        assert_eq!(map_zalo_to_tg_native_reaction("/-rose"), None);
        assert_eq!(map_zalo_to_tg_native_reaction("/-beer"), None);
    }
}
