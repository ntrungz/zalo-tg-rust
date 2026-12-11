pub mod attachments;
pub mod cache;
pub mod events;
pub mod media;
pub mod messages;
pub mod polls;

use crate::store::{alias_cache, friends_cache, topics, ZaloFriend};
use crate::zalo::handler::cache::{
    is_member_cache_loaded, mark_member_cache_loaded, populate_group_member_cache,
};
use crate::zalo::handler::events::{
    handle_friend_event, handle_group_event, handle_reaction, handle_seen_messages, handle_typing,
    handle_undo,
};
use crate::zalo::handler::messages::handle_zalo_message;
use crate::zalo::zca::models::{val_str, ThreadType, ZaloEvent, ZaloMessage};
use crate::zalo::zca::ZaloApi;
use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot};

pub use cache::{refresh_group_member_cache, reset_member_cache_loaded};

static ACTIVE_HANDLER_API: LazyLock<Mutex<Option<Arc<ZaloApi>>>> =
    LazyLock::new(|| Mutex::new(None));

struct PendingHistoryState {
    api_ptr: usize,
    group_id: String,
    count: usize,
    pages: usize,
    messages: Vec<ZaloMessage>,
    seen: HashSet<String>,
    tx: Option<oneshot::Sender<Result<Vec<ZaloMessage>>>>,
}

static PENDING_HISTORY: LazyLock<Mutex<Option<PendingHistoryState>>> =
    LazyLock::new(|| Mutex::new(None));

fn finalize_history_messages(messages: Vec<ZaloMessage>, count: usize) -> Vec<ZaloMessage> {
    let parse_ts = |m: &ZaloMessage| -> i64 { m.data.ts.trim().parse::<i64>().unwrap_or(0) };
    let mut newest = messages;
    newest.sort_by(|a, b| parse_ts(b).cmp(&parse_ts(a)));
    newest.truncate(count);
    newest.sort_by(|a, b| parse_ts(a).cmp(&parse_ts(b)));
    newest
}

pub async fn request_group_history(
    api: &ZaloApi,
    group_id: &str,
    max_messages: usize,
) -> Result<Vec<ZaloMessage>> {
    let api_ptr = api as *const ZaloApi as usize;
    let (tx, rx) = oneshot::channel();
    {
        let mut guard = PENDING_HISTORY.lock().unwrap();
        if guard.is_some() {
            bail!("Đang có một yêu cầu /history khác chạy.");
        }
        *guard = Some(PendingHistoryState {
            api_ptr,
            group_id: group_id.to_string(),
            count: max_messages,
            pages: 0,
            messages: Vec::new(),
            seen: HashSet::new(),
            tx: Some(tx),
        });
    }

    api.listener.request_old_messages(ThreadType::Group, None);

    match tokio::time::timeout(Duration::from_secs(20), rx).await {
        Ok(Ok(res)) => res,
        Ok(Err(_)) => Err(anyhow!("History request channel closed.")),
        Err(_) => {
            let taken = PENDING_HISTORY.lock().unwrap().take();
            if let Some(state) = taken {
                if !state.messages.is_empty() {
                    return Ok(finalize_history_messages(state.messages, state.count));
                }
            }
            Err(anyhow!("Zalo không trả dữ liệu lịch sử trong 20 giây."))
        }
    }
}

pub async fn replay_history_messages(messages: Vec<ZaloMessage>, gap_ms: u64) -> usize {
    let Some(api) = ACTIVE_HANDLER_API.lock().unwrap().clone() else {
        return 0;
    };
    let mut processed = 0usize;
    for msg in messages {
        handle_zalo_message(&api, msg).await;
        processed += 1;
        if gap_ms > 0 {
            tokio::time::sleep(Duration::from_millis(gap_ms)).await;
        }
    }
    processed
}

fn handle_old_messages_event(api: &Arc<ZaloApi>, messages: Vec<ZaloMessage>, old_type: ThreadType) {
    if messages.is_empty() {
        return;
    }

    let api_ptr = Arc::as_ptr(api) as usize;
    let mut next_last_msg_id: Option<String> = None;
    let mut completed_state: Option<PendingHistoryState> = None;
    let mut matched_history_request = false;

    {
        let mut guard = PENDING_HISTORY.lock().unwrap();
        if let Some(req) = guard.as_mut() {
            if req.api_ptr == api_ptr && old_type == ThreadType::Group {
                matched_history_request = true;
                req.pages += 1;
                for msg in &messages {
                    if msg.thread_id != req.group_id {
                        continue;
                    }
                    let id = if !msg.data.msg_id.is_empty() {
                        msg.data.msg_id.clone()
                    } else {
                        format!("{}:{}", msg.data.ts, req.messages.len())
                    };
                    if req.seen.insert(id) {
                        req.messages.push(msg.clone());
                    }
                }

                if req.messages.len() >= req.count || req.pages >= 5 {
                    completed_state = guard.take();
                } else {
                    let mut sorted = messages.clone();
                    sorted.sort_by_key(|m| m.data.ts.trim().parse::<i64>().unwrap_or(0));
                    let oldest_id = sorted
                        .first()
                        .map(|m| m.data.msg_id.clone())
                        .filter(|s| !s.is_empty());
                    if let Some(last_id) = oldest_id {
                        next_last_msg_id = Some(last_id);
                    } else {
                        completed_state = guard.take();
                    }
                }
            }
        }
    }

    if let Some(mut state) = completed_state {
        let msgs = finalize_history_messages(state.messages, state.count);
        if let Some(tx) = state.tx.take() {
            let _ = tx.send(Ok(msgs));
        }
        return;
    }
    if let Some(last_id) = next_last_msg_id {
        api.listener
            .request_old_messages(ThreadType::Group, Some(&last_id));
        return;
    }
    if matched_history_request {
        return;
    }

    let mut sorted = messages;
    sorted.sort_by_key(|m| m.data.ts.trim().parse::<i64>().unwrap_or(0));
    println!(
        "[Zalo→TG] Catch-up old_messages: replay {} item(s)",
        sorted.len()
    );
    let api_c = Arc::clone(api);
    tokio::spawn(async move {
        for old_msg in sorted {
            handle_zalo_message(&api_c, old_msg).await;
        }
    });
}

async fn load_address_book(api: &ZaloApi) {
    let mut alias_count = 0usize;
    match api.get_alias_list(None, None).await {
        Ok(val) => {
            let items_arr = val
                .get("items")
                .or_else(|| val.pointer("/data/items"))
                .and_then(|v| v.as_array())
                .or_else(|| val.as_array());
            if let Some(arr) = items_arr {
                let pairs: Vec<(String, String)> = arr
                    .iter()
                    .filter_map(|item| {
                        let uid = item.get("userId").map(val_str).unwrap_or_default();
                        let alias = item
                            .get("alias")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if uid.is_empty() || alias.is_empty() {
                            None
                        } else {
                            Some((uid, alias))
                        }
                    })
                    .collect();
                alias_count = pairs.len();
                if !pairs.is_empty() {
                    alias_cache().set_all(&pairs);
                }
            }
        }
        Err(err) => {
            eprintln!("[Zalo] Failed to load alias list: {err}");
        }
    }

    let mut friend_count = 0usize;
    match api.get_all_friends(None, None).await {
        Ok(val) => {
            let friends_arr = val
                .as_array()
                .or_else(|| val.get("data").and_then(|v| v.as_array()));
            if let Some(arr) = friends_arr {
                let list: Vec<ZaloFriend> = arr
                    .iter()
                    .filter_map(|f| {
                        let user_id = f.get("userId").map(val_str).unwrap_or_default();
                        if user_id.is_empty() {
                            return None;
                        }
                        let pick = |k: &str| -> Option<String> {
                            f.get(k)
                                .and_then(|v| v.as_str())
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                        };
                        let display_name = pick("displayName")
                            .or_else(|| pick("zaloName"))
                            .or_else(|| pick("username"))
                            .unwrap_or_else(|| user_id.clone());
                        Some(ZaloFriend {
                            user_id,
                            display_name,
                            alias: None,
                        })
                    })
                    .collect();
                friend_count = list.len();
                if !list.is_empty() {
                    friends_cache().set(list);
                }
            }
        }
        Err(err) => {
            eprintln!("[Zalo] Failed to load friend list: {err}");
        }
    }

    println!(
        "[Zalo] Loaded {} contact names ({alias_count} aliases, {friend_count} friends)",
        alias_cache().size()
    );
}

pub async fn setup_zalo_handler(api: Arc<ZaloApi>) {
    *ACTIVE_HANDLER_API.lock().unwrap() = Some(Arc::clone(&api));
    let mut rx = api.listener.subscribe();

    // Pre-populate userCache for all existing group topics in background (staggered 2s)
    let startup_groups: Vec<String> = topics()
        .all()
        .into_iter()
        .filter(|e| e.r#type == ThreadType::Group.as_u8())
        .map(|e| e.zalo_id)
        .collect();
    if !startup_groups.is_empty() {
        let api_bg = Arc::clone(&api);
        tokio::spawn(async move {
            for (i, gid) in startup_groups.into_iter().enumerate() {
                if is_member_cache_loaded(&gid) {
                    continue;
                }
                if i > 0 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                mark_member_cache_loaded(&gid);
                populate_group_member_cache(&api_bg, &gid).await;
            }
        });
    }

    // Load address-book names before processing incoming events
    load_address_book(&api).await;

    // Spawn the listener loop; breaks cleanly on Disconnected/Closed or channel closed.
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ZaloEvent::Message(msg)) => {
                    let api_c = Arc::clone(&api);
                    tokio::spawn(async move {
                        handle_zalo_message(&api_c, msg).await;
                    });
                }
                Ok(ZaloEvent::OldMessages(msgs, old_type)) => {
                    handle_old_messages_event(&api, msgs, old_type);
                }
                Ok(ZaloEvent::Undo(undo)) => {
                    tokio::spawn(async move {
                        handle_undo(&undo).await;
                    });
                }
                Ok(ZaloEvent::Reaction(reaction)) => {
                    let api_c = Arc::clone(&api);
                    tokio::spawn(async move {
                        handle_reaction(&api_c, &reaction).await;
                    });
                }
                Ok(ZaloEvent::OldReactions(reactions, is_group)) => {
                    if !reactions.is_empty() {
                        println!(
                            "[Zalo→TG] Catch-up old_reactions: replay {} item(s), isGroup={is_group}",
                            reactions.len()
                        );
                        let api_c = Arc::clone(&api);
                        tokio::spawn(async move {
                            for mut r in reactions {
                                if !r.is_group && is_group {
                                    r.is_group = is_group;
                                }
                                handle_reaction(&api_c, &r).await;
                            }
                        });
                    }
                }
                Ok(ZaloEvent::GroupEvent(evt)) => {
                    let api_c = Arc::clone(&api);
                    tokio::spawn(async move {
                        handle_group_event(&api_c, &evt).await;
                    });
                }
                Ok(ZaloEvent::FriendEvent(evt)) => {
                    let api_c = Arc::clone(&api);
                    tokio::spawn(async move {
                        handle_friend_event(&api_c, &evt).await;
                    });
                }
                Ok(ZaloEvent::Typing(typing)) => {
                    tokio::spawn(async move {
                        handle_typing(&typing).await;
                    });
                }
                Ok(ZaloEvent::SeenMessages(msgs)) => {
                    tokio::spawn(async move {
                        handle_seen_messages(&msgs).await;
                    });
                }
                Ok(ZaloEvent::Disconnected { .. }) | Ok(ZaloEvent::Closed { .. }) => {
                    break;
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    eprintln!("[ZaloHandler] Listener lagged by {skipped} event(s)");
                }
                Err(broadcast::error::RecvError::Closed) => {
                    break;
                }
            }
        }
    });
}

#[allow(dead_code)]
fn _ensure_value_import(_: Value) {}
