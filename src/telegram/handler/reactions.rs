use super::current_zalo_api;
use crate::store::{
    mark_recalled, msg_store, reaction_echo_store, reaction_event_dedupe_store, sent_msg_store,
    topics,
};
use crate::telegram::api::tg;
use crate::telegram::bot::Ctx;
use crate::telegram::types::ReactionType;
use crate::util::zalo_retry::with_zalo_retry;
use crate::zalo::zca::models::{ReactionDest, Reactions, ThreadType, UndoOptions};
use serde_json::json;
use std::collections::HashSet;

const RECALL_TRIGGER_EMOJI: &str = "🙈";

pub fn tg_emoji_to_zalo(emoji: &str) -> Option<Reactions> {
    match emoji {
        "❤" | "❤️" | "🔥" => Some(Reactions::Heart),
        "👍" => Some(Reactions::Like),
        "👎" => Some(Reactions::Dislike),
        "😄" | "😁" => Some(Reactions::Haha),
        "😢" => Some(Reactions::Cry),
        "😭" => Some(Reactions::VerySad),
        "😮" | "😱" | "🤯" => Some(Reactions::Wow),
        "😡" | "🤬" => Some(Reactions::Angry),
        "😘" => Some(Reactions::Kiss),
        "🥰" | "😍" => Some(Reactions::Love),
        "🤣" | "😂" => Some(Reactions::TearsOfJoy),
        "💩" => Some(Reactions::Shit),
        "🌹" => Some(Reactions::Rose),
        "💔" => Some(Reactions::BrokenHeart),
        "😕" | "🤔" => Some(Reactions::Confused),
        "😉" => Some(Reactions::Wink),
        "👌" | "🏆" | "💯" => Some(Reactions::Ok),
        "✌️" | "✌" => Some(Reactions::Peace),
        "🙏" => Some(Reactions::Pray),
        "👊" => Some(Reactions::Punch),
        "🎉" => Some(Reactions::Birthday),
        "😎" | "🤩" => Some(Reactions::Cool),
        _ => None,
    }
}

fn extract_emojis(list: &[ReactionType]) -> Vec<&str> {
    list.iter()
        .filter(|r| r.r#type == "emoji")
        .filter_map(|r| r.emoji.as_deref())
        .collect()
}

pub async fn dispatch_message_reaction(ctx: &Ctx) {
    let Some(api) = current_zalo_api() else {
        return;
    };
    let Some(update) = ctx.update.message_reaction.as_ref() else {
        return;
    };

    let old_emojis: HashSet<&str> = extract_emojis(&update.old_reaction).into_iter().collect();
    let new_emojis = extract_emojis(&update.new_reaction);
    let added: Vec<&str> = new_emojis
        .iter()
        .copied()
        .filter(|e| !old_emojis.contains(e))
        .collect();

    let tg_msg_id = update.message_id;
    let actor_id = update
        .user
        .as_ref()
        .map(|u| u.id.to_string())
        .or_else(|| update.actor_chat.as_ref().map(|c| c.id.to_string()))
        .unwrap_or_else(|| "unknown".to_string());
    let chat_id = update.chat.id;

    // ── Reaction removal (Reactions::None) ───────────────────────────────────
    if added.is_empty() {
        let removed: Vec<&str> = old_emojis
            .iter()
            .copied()
            .filter(|e| *e != RECALL_TRIGGER_EMOJI && !new_emojis.contains(e))
            .collect();
        if removed.is_empty() || !new_emojis.is_empty() {
            return;
        }
        let removed_emoji = removed[0];
        let dedupe_key = format!("remove:{removed_emoji}");
        if reaction_event_dedupe_store().is_duplicate_tg_outbound(
            chat_id,
            tg_msg_id,
            &actor_id,
            &dedupe_key,
        ) {
            return;
        }
        let Some(quote) = msg_store().get_quote(tg_msg_id) else {
            return;
        };
        let zalo_thread_type = if quote.thread_type == 1 {
            ThreadType::Group
        } else {
            ThreadType::User
        };
        let none_icon = Reactions::None.as_str();
        reaction_echo_store().mark(&quote.zalo_id, &quote.msg_id, none_icon);
        let dest = ReactionDest {
            msg_id: quote.msg_id.clone(),
            cli_msg_id: quote.cli_msg_id.clone(),
            thread_id: quote.zalo_id.clone(),
            thread_type: zalo_thread_type,
        };
        if let Err(err) = api.add_reaction(Reactions::None, dest).await {
            reaction_echo_store().cancel(&quote.zalo_id, &quote.msg_id, none_icon);
            crate::log_error!("[TG→Zalo] Reaction removal error: {err}");
        } else {
            crate::log_info!(
                "[TG→Zalo] Reaction \"{removed_emoji}\" removed → Zalo None on msg {}",
                quote.msg_id
            );
        }
        return;
    }

    let tg_emoji = added[0];

    // ── Recall shortcut: react 🙈 to undo a message ──────────────────────────
    if tg_emoji == RECALL_TRIGGER_EMOJI {
        if reaction_event_dedupe_store()
            .is_duplicate_tg_outbound(chat_id, tg_msg_id, &actor_id, tg_emoji)
        {
            return;
        }

        let mut target_zalo_id: Option<String> = None;
        let mut target_thread_type: u8 = 0;

        let undo_res: anyhow::Result<()> = async {
            if let Some(sent) = sent_msg_store().get(tg_msg_id) {
                target_zalo_id = Some(sent.zalo_id.clone());
                target_thread_type = sent.thread_type;
                let ztype = if sent.thread_type == 1 {
                    ThreadType::Group
                } else {
                    ThreadType::User
                };
                for mid in &sent.msg_ids {
                    let payload = UndoOptions {
                        msg_id: mid.clone(),
                        cli_msg_id: "0".to_string(),
                    };
                    let zid = sent.zalo_id.clone();
                    with_zalo_retry("undo", || {
                        let p = payload.clone();
                        let z = zid.clone();
                        let a = api.clone();
                        async move { a.undo(p, &z, ztype).await }
                    })
                    .await?;
                    mark_recalled(mid);
                }
            } else if let Some(quote) = msg_store().get_quote(tg_msg_id) {
                target_zalo_id = Some(quote.zalo_id.clone());
                target_thread_type = quote.thread_type;
                let ztype = if quote.thread_type == 1 {
                    ThreadType::Group
                } else {
                    ThreadType::User
                };
                let cli = if quote.cli_msg_id.is_empty() {
                    "0".to_string()
                } else {
                    quote.cli_msg_id.clone()
                };
                let payload = UndoOptions {
                    msg_id: quote.msg_id.clone(),
                    cli_msg_id: cli,
                };
                let zid = quote.zalo_id.clone();
                with_zalo_retry("undo", || {
                    let p = payload.clone();
                    let z = zid.clone();
                    let a = api.clone();
                    async move { a.undo(p, &z, ztype).await }
                })
                .await?;
                mark_recalled(&quote.msg_id);
            } else {
                crate::log_info!("[TG→Zalo] Recall(🙈): no Zalo mapping for TG msg {tg_msg_id}");
                return Ok(());
            }

            if let Err(del_err) = tg().delete_message(chat_id, tg_msg_id).await {
                crate::log_warn!(
                    "[TG→Zalo] Recall(🙈): Zalo recalled but TG delete failed: {del_err}"
                );
            }
            crate::log_info!("[TG→Zalo] Recall(🙈) on TG msg {tg_msg_id}");
            Ok(())
        }
        .await;

        if let Err(err) = undo_res {
            crate::log_error!("[TG→Zalo] Recall(🙈) error: {err}");
            let topic_id = target_zalo_id
                .as_deref()
                .and_then(|zid| topics().get_topic_by_zalo(zid, target_thread_type));
            let opts = topic_id
                .map(|tid| json!({ "message_thread_id": tid }))
                .unwrap_or_else(|| json!({}));
            let _ = tg()
                .send_message(
                    chat_id,
                    "❌ Không thu hồi được (chỉ thu hồi được tin của bạn, trong thời gian Zalo cho phép).",
                    opts,
                )
                .await;
        }
        return;
    }

    if reaction_event_dedupe_store()
        .is_duplicate_tg_outbound(chat_id, tg_msg_id, &actor_id, tg_emoji)
    {
        crate::log_info!(
            "[TG→Zalo] Reaction: skip duplicate update chat={chat_id} msg={tg_msg_id} actor={actor_id} emoji={tg_emoji}"
        );
        return;
    }

    let Some(zalo_reaction) = tg_emoji_to_zalo(tg_emoji) else {
        crate::log_info!("[TG→Zalo] Reaction: no Zalo map for TG emoji \"{tg_emoji}\"");
        return;
    };

    let Some(quote) = msg_store().get_quote(tg_msg_id) else {
        crate::log_info!("[TG→Zalo] Reaction: no Zalo quote for TG msg {tg_msg_id}");
        return;
    };

    let zalo_thread_type = if quote.thread_type == 1 {
        ThreadType::Group
    } else {
        ThreadType::User
    };
    let icon_str = zalo_reaction.as_str().to_string();

    reaction_echo_store().mark(&quote.zalo_id, &quote.msg_id, &icon_str);
    let dest = ReactionDest {
        msg_id: quote.msg_id.clone(),
        cli_msg_id: quote.cli_msg_id.clone(),
        thread_id: quote.zalo_id.clone(),
        thread_type: zalo_thread_type,
    };
    if let Err(err) = api.add_reaction(zalo_reaction, dest).await {
        reaction_echo_store().cancel(&quote.zalo_id, &quote.msg_id, &icon_str);
        crate::log_error!("[TG→Zalo] Reaction error: {err}");
    } else {
        crate::log_info!(
            "[TG→Zalo] Reaction \"{tg_emoji}\" → Zalo \"{icon_str}\" on msg {}",
            quote.msg_id
        );
    }
}
