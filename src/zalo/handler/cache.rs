use crate::config;
use crate::store::{alias_cache, friends_cache, topics, user_cache, TopicEntry};
use crate::util::format::{escape_html, topic_name};
use crate::util::media::{clean_temp, download_to_temp};
use crate::zalo::app_api::{app_get_group_info_full, app_get_group_members_info};
use crate::zalo::handler::media::{
    telegram_media_file, tg_create_forum_topic_with_color, tg_edit_forum_topic,
    tg_pin_chat_message, tg_send_photo, with_local_media_fallback,
};
use crate::zalo::zca::models::{val_str, ThreadType};
use crate::zalo::zca::ZaloApi;
use anyhow::{anyhow, Result};
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{LazyLock, Mutex};
use tokio::sync::watch;

const GROUP_INFO_TTL_MS: i64 = 5 * 60 * 1000;
const MUTED_GROUPS_TTL_MS: i64 = 60 * 1000;

static MEMBER_CACHE_LOADED: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

#[derive(Debug, Clone)]
struct GroupInfoEntry {
    name: String,
    avt: Option<String>,
    ts: i64,
}

static GROUP_INFO_CACHE: LazyLock<Mutex<HashMap<String, GroupInfoEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone)]
struct MutedCache {
    groups: HashSet<String>,
    peers: HashSet<String>,
    ts: i64,
}

static MUTED_CACHE: LazyLock<Mutex<Option<MutedCache>>> = LazyLock::new(|| Mutex::new(None));

type TopicWaiterTx = watch::Sender<Option<std::result::Result<i64, String>>>;
static PENDING_TOPICS: LazyLock<tokio::sync::Mutex<HashMap<String, TopicWaiterTx>>> =
    LazyLock::new(|| tokio::sync::Mutex::new(HashMap::new()));

pub fn is_member_cache_loaded(group_id: &str) -> bool {
    MEMBER_CACHE_LOADED.lock().unwrap().contains(group_id)
}

pub fn mark_member_cache_loaded(group_id: &str) {
    MEMBER_CACHE_LOADED
        .lock()
        .unwrap()
        .insert(group_id.to_string());
}

pub fn reset_member_cache_loaded() {
    MEMBER_CACHE_LOADED.lock().unwrap().clear();
}

pub async fn refresh_group_member_cache(api: &ZaloApi, group_id: &str) {
    MEMBER_CACHE_LOADED.lock().unwrap().remove(group_id);
    populate_group_member_cache(api, group_id).await;
}

pub fn invalidate_group_info_cache(group_id: &str) {
    GROUP_INFO_CACHE.lock().unwrap().remove(group_id);
}

fn extract_profile_name(profile: &Value) -> Option<String> {
    let dname = profile
        .get("displayName")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let zname = profile
        .get("zaloName")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    dname.or(zname).map(|s| s.to_string())
}

pub async fn populate_group_member_cache(api: &ZaloApi, group_id: &str) {
    let group_ids = [group_id.to_string()];
    let web_info_fut = api.get_group_info(&group_ids);
    let total_member = match web_info_fut.await {
        Ok(info) => info
            .get("gridInfoMap")
            .and_then(|m| m.get(group_id))
            .and_then(|g| g.get("totalMember"))
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
        Err(_) => None,
    };

    let mut used_fallback = false;
    let (known_names, all_uids, fallback_total) = if let Some(app_data) =
        app_get_group_info_full(group_id).await
    {
        let mut kn = HashMap::new();
        for (id, name) in app_data.current_mems {
            kn.insert(id, name);
        }
        let uids: Vec<String> = app_data
            .mem_ver_list
            .iter()
            .filter_map(|s| s.split('_').next().map(|u| u.trim().to_string()))
            .filter(|u| !u.is_empty())
            .collect();
        (kn, uids, app_data.total_member)
    } else {
        used_fallback = true;
        eprintln!(
                "[Zalo] PC App API unavailable for group {group_id}, falling back to web API (limited for hidden-member groups). Run /loginapp for full data."
            );
        let Ok(info) = api.get_group_info(&[group_id.to_string()]).await else {
            eprintln!("[Zalo] getGroupInfo: no data for group {group_id}");
            return;
        };
        let Some(g) = info.get("gridInfoMap").and_then(|m| m.get(group_id)) else {
            eprintln!("[Zalo] getGroupInfo: no data for group {group_id}");
            return;
        };
        let mut kn = HashMap::new();
        if let Some(mems) = g.get("currentMems").and_then(|v| v.as_array()) {
            for m in mems {
                let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
                if !id.is_empty() {
                    if let Some(name) = extract_profile_name(m) {
                        kn.insert(id.to_string(), name);
                    }
                }
            }
        }
        let uids: Vec<String> = g
            .get("memVerList")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .filter_map(|s| s.split('_').next())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let tm = g
            .get("totalMember")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize);
        (kn, uids, tm)
    };

    if all_uids.is_empty() {
        eprintln!(
            "[Zalo] group {group_id}: empty memVerList (totalMember={:?})",
            fallback_total
        );
        if total_member.unwrap_or(0) > 0 {
            eprintln!(
                "[Zalo] → Group has {} members but API returned no member IDs. The group likely has \"hide member list\" enabled. Run /loginapp to enable full member scanning via PC App API.",
                total_member.unwrap_or(0)
            );
        }
        return;
    }

    if used_fallback {
        if let Some(tm) = total_member {
            if all_uids.len() < tm {
                eprintln!(
                    "[Zalo] group {group_id}: web API returned {}/{} members (likely hidden-member group). Run /loginapp for full list.",
                    all_uids.len(),
                    tm
                );
            }
        }
    }

    let mut saved = 0usize;
    let mut missing_uids = Vec::new();
    for uid in &all_uids {
        if let Some(name) = known_names.get(uid) {
            user_cache().save_for_group(uid, name, group_id);
            saved += 1;
        } else {
            missing_uids.push(uid.clone());
        }
    }

    if !missing_uids.is_empty() {
        let app_names = app_get_group_members_info(&missing_uids).await;
        let mut still_missing = Vec::new();
        for uid in &missing_uids {
            if let Some(name) = app_names.as_ref().and_then(|m| m.get(uid)) {
                user_cache().save_for_group(uid, name, group_id);
                saved += 1;
            } else {
                still_missing.push(uid.clone());
            }
        }

        if !still_missing.is_empty() {
            for batch in still_missing.chunks(50) {
                if let Ok(resp) = api.get_user_info(batch).await {
                    let changed = resp.get("changed_profiles");
                    let unchanged = resp.get("unchanged_profiles");
                    for uid in batch {
                        let uid_key = if uid.contains('_') {
                            uid.clone()
                        } else {
                            format!("{uid}_0")
                        };
                        let profile = changed
                            .and_then(|m| m.get(&uid_key).or_else(|| m.get(uid)))
                            .or_else(|| {
                                unchanged.and_then(|m| m.get(&uid_key).or_else(|| m.get(uid)))
                            });
                        if let Some(name) = profile.and_then(extract_profile_name) {
                            user_cache().save_for_group(uid, &name, group_id);
                            saved += 1;
                        }
                    }
                }
            }
        }
    }

    let suffix = if missing_uids.is_empty() {
        " (all from currentMems)".to_string()
    } else {
        format!(
            " (currentMems: {}, extra fetch: {})",
            known_names.len(),
            missing_uids.len()
        )
    };
    let partial = if used_fallback && total_member.map_or(false, |tm| all_uids.len() < tm) {
        format!(
            " — partial! Run /loginapp for full {} members",
            total_member.unwrap_or(0)
        )
    } else {
        String::new()
    };
    println!(
        "[Zalo] Cached {saved}/{} members for group {group_id}{suffix}{partial}",
        all_uids.len()
    );
}

pub async fn get_cached_group_info(
    api: &ZaloApi,
    zalo_id: &str,
) -> (Option<String>, Option<String>) {
    let now = Utc::now().timestamp_millis();
    if let Some(hit) = GROUP_INFO_CACHE.lock().unwrap().get(zalo_id).cloned() {
        if now - hit.ts < GROUP_INFO_TTL_MS {
            return (Some(hit.name), hit.avt);
        }
    }

    match api.get_group_info(&[zalo_id.to_string()]).await {
        Ok(info) => {
            let g = info.get("gridInfoMap").and_then(|m| m.get(zalo_id));
            let name = g
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let avt = g
                .and_then(|v| v.get("avt"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let entry = GroupInfoEntry {
                name: name.clone(),
                avt: avt.clone(),
                ts: Utc::now().timestamp_millis(),
            };
            GROUP_INFO_CACHE
                .lock()
                .unwrap()
                .insert(zalo_id.to_string(), entry);
            (Some(name), avt)
        }
        Err(_) => (None, None),
    }
}

fn is_active_mute(entry: &Value) -> bool {
    let duration = entry.get("duration").and_then(|v| v.as_i64()).unwrap_or(0);
    if duration == -1 {
        return true;
    }
    if duration <= 0 {
        return false;
    }
    let start_time = entry.get("startTime").and_then(|v| v.as_i64()).unwrap_or(0);
    let now = entry
        .get("currentTime")
        .or_else(|| entry.get("systemTime"))
        .and_then(|v| v.as_i64())
        .unwrap_or_else(|| Utc::now().timestamp());
    now < start_time + duration
}

async fn get_muted_zalo_ids(api: &ZaloApi) -> (HashSet<String>, HashSet<String>) {
    let now = Utc::now().timestamp_millis();
    if let Some(cached) = MUTED_CACHE.lock().unwrap().as_ref().cloned() {
        if now - cached.ts < MUTED_GROUPS_TTL_MS {
            return (cached.groups, cached.peers);
        }
    }

    match api.get_mute().await {
        Ok(mute_info) => {
            let extract = |key: &str| -> HashSet<String> {
                mute_info
                    .get(key)
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter(|e| is_active_mute(e))
                            .filter_map(|e| e.get("id").map(val_str))
                            .filter(|id| !id.is_empty())
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let groups = extract("groupChatEntries");
            let peers = extract("chatEntries");
            *MUTED_CACHE.lock().unwrap() = Some(MutedCache {
                groups: groups.clone(),
                peers: peers.clone(),
                ts: Utc::now().timestamp_millis(),
            });
            (groups, peers)
        }
        Err(err) => {
            eprintln!("[Zalo→TG] Failed to fetch Zalo mute state: {err}");
            (HashSet::new(), HashSet::new())
        }
    }
}

pub async fn is_muted_zalo_group(api: &ZaloApi, group_id: &str) -> bool {
    if !config::get().zalo.skip_muted_groups {
        return false;
    }
    let (groups, _) = get_muted_zalo_ids(api).await;
    groups.contains(group_id)
}

pub async fn is_muted_on_zalo(api: &ZaloApi, thread_id: &str, thread_type: u8) -> bool {
    if !config::get().zalo.mute_silent_mirror {
        return false;
    }
    let (groups, peers) = get_muted_zalo_ids(api).await;
    if thread_type == ThreadType::Group.as_u8() {
        groups.contains(thread_id)
    } else {
        peers.contains(thread_id)
    }
}

pub async fn resolve_user_display_name(
    api: &ZaloApi,
    uid: Option<&str>,
    fallback: &str,
    group_id: Option<&str>,
) -> String {
    let clean_uid = uid.map(|s| s.trim()).unwrap_or("");
    if clean_uid.is_empty() {
        return fallback.to_string();
    }

    let friend = friends_cache().get(clean_uid);
    let contact_name = friend
        .as_ref()
        .and_then(|f| f.alias.as_deref())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            alias_cache()
                .get(clean_uid)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            friend
                .as_ref()
                .map(|f| f.display_name.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    if let Some(name) = contact_name {
        return name;
    }

    if let Some(gid) = group_id {
        if let Some(group_name) = user_cache().get_name_in_group(clean_uid, gid) {
            let trimmed = group_name.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }

    if let Some(cached) = user_cache().get_name(clean_uid) {
        let trimmed = cached.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    match api.get_user_info(&[clean_uid.to_string()]).await {
        Ok(resp) => {
            let uid_key = if clean_uid.contains('_') {
                clean_uid.to_string()
            } else {
                format!("{clean_uid}_0")
            };
            let profile = resp
                .get("changed_profiles")
                .and_then(|m| m.get(&uid_key).or_else(|| m.get(clean_uid)))
                .or_else(|| {
                    resp.get("unchanged_profiles")
                        .and_then(|m| m.get(&uid_key).or_else(|| m.get(clean_uid)))
                });
            if let Some(name) = profile.and_then(extract_profile_name) {
                user_cache().save(clean_uid, &name);
                return name;
            }
        }
        Err(err) => {
            eprintln!("[Zalo] resolveUserDisplayName failed for {clean_uid}: {err}");
        }
    }

    if !fallback.is_empty() && fallback != "ai đó" {
        fallback.to_string()
    } else if !clean_uid.is_empty() {
        clean_uid.to_string()
    } else {
        fallback.to_string()
    }
}

pub fn is_topic_deleted_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    msg.contains("message thread not found")
        || msg.contains("TOPIC_CLOSED")
        || msg.contains("thread not found")
}

pub async fn maybe_rename_existing_dm_topic(
    topic_id: i64,
    zalo_id: &str,
    display_name: &str,
) -> Result<()> {
    let Some(entry) = topics().get_entry_by_topic(topic_id) else {
        return Ok(());
    };
    if entry.r#type != ThreadType::User.as_u8() || entry.name == display_name {
        return Ok(());
    }

    let next_name = topic_name(display_name, ThreadType::User.as_u8());
    let group_id = config::get().telegram.group_id;
    match tg_edit_forum_topic(group_id, topic_id, &next_name).await {
        Ok(_) => {
            topics().update_name(topic_id, display_name);
            println!(
                "[Zalo→TG] Renamed DM topic for {zalo_id}: \"{}\" → \"{display_name}\"",
                entry.name
            );
        }
        Err(err) => {
            if is_topic_deleted_error(&err) {
                return Err(err);
            }
            let msg = err.to_string().to_ascii_lowercase();
            if msg.contains("topic_not_modified") || msg.contains("topic not modified") {
                topics().update_name(topic_id, display_name);
                return Ok(());
            }
            eprintln!("[Zalo→TG] Failed to rename DM topic {topic_id} for {zalo_id}: {err}");
        }
    }
    Ok(())
}

async fn do_create_topic(
    zalo_id: &str,
    thread_type: u8,
    display_name: &str,
    avatar_url: Option<&str>,
) -> Result<i64> {
    if let Some(existing) = topics().get_topic_by_zalo(zalo_id, thread_type) {
        return Ok(existing);
    }

    let name = topic_name(display_name, thread_type);
    let color = if thread_type == ThreadType::Group.as_u8() {
        0xFF93B2
    } else {
        0x6FB9F0
    };
    let group_id = config::get().telegram.group_id;

    let topic_id = match tg_create_forum_topic_with_color(group_id, &name, color).await {
        Ok(topic) => topic.message_thread_id,
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("not enough rights")
                || msg.contains("TOPIC_")
                || msg.contains("rights to manage")
            {
                eprintln!(
                    "[Zalo→TG] Cannot create topic — bot lacks \"Manage Topics\" admin right. Falling back to General topic."
                );
                let fallback_id = 1;
                topics().set(TopicEntry {
                    topic_id: fallback_id,
                    zalo_id: zalo_id.to_string(),
                    r#type: thread_type,
                    name: display_name.to_string(),
                });
                return Ok(fallback_id);
            }
            return Err(err);
        }
    };

    topics().set(TopicEntry {
        topic_id,
        zalo_id: zalo_id.to_string(),
        r#type: thread_type,
        name: display_name.to_string(),
    });
    println!("[Zalo→TG] New topic: \"{name}\" (topicId={topic_id})");

    if thread_type == ThreadType::Group.as_u8() {
        if let Some(avt_url) = avatar_url {
            let fname = format!("avatar_{}.jpg", Utc::now().timestamp_millis());
            match download_to_temp(avt_url, Some(&fname), 3).await {
                Ok(local_path) => {
                    let cap = format!("🖼 Ảnh đại diện nhóm <b>{}</b>", escape_html(display_name));
                    let send_res = with_local_media_fallback(
                        |force_multipart| {
                            let extra = json!({
                                "message_thread_id": topic_id,
                                "caption": cap.clone(),
                                "parse_mode": "HTML",
                            });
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
                        "Group avatar upload",
                    )
                    .await;
                    match send_res {
                        Ok(avatar_msg) => {
                            let _ =
                                tg_pin_chat_message(group_id, avatar_msg.message_id, true).await;
                        }
                        Err(avatar_err) => {
                            eprintln!(
                                "[Zalo→TG] Failed to pin group avatar for {display_name}: {avatar_err}"
                            );
                        }
                    }
                    clean_temp(&local_path).await;
                }
                Err(avatar_err) => {
                    eprintln!(
                        "[Zalo→TG] Failed to pin group avatar for {display_name}: {avatar_err}"
                    );
                }
            }
        }
    }

    Ok(topic_id)
}

pub async fn get_or_create_topic(
    zalo_id: &str,
    thread_type: u8,
    display_name: &str,
    avatar_url: Option<&str>,
    force_recreate: bool,
) -> Result<i64> {
    if !force_recreate {
        if let Some(existing) = topics().get_topic_by_zalo(zalo_id, thread_type) {
            maybe_rename_existing_dm_topic(existing, zalo_id, display_name).await?;
            return Ok(existing);
        }
    }

    let pending_key = format!("{thread_type}:{zalo_id}");
    let maybe_rx = {
        let mut map = PENDING_TOPICS.lock().await;
        if let Some(tx) = map.get(&pending_key) {
            Some(tx.subscribe())
        } else {
            let (tx, _rx) = watch::channel(None);
            map.insert(pending_key.clone(), tx);
            None
        }
    };

    if let Some(mut rx) = maybe_rx {
        let _ = rx.wait_for(|v| v.is_some()).await;
        let val = rx
            .borrow()
            .clone()
            .ok_or_else(|| anyhow!("Topic waiter closed"))?;
        return val.map_err(|s| anyhow!(s));
    }

    let res = do_create_topic(zalo_id, thread_type, display_name, avatar_url).await;
    let tx = PENDING_TOPICS.lock().await.remove(&pending_key);
    if let Some(tx) = tx {
        let send_val = match &res {
            Ok(id) => Ok(*id),
            Err(e) => Err(e.to_string()),
        };
        let _ = tx.send(Some(send_val));
    }
    res
}

pub async fn send_with_topic_recovery<T, F, Fut>(
    zalo_id: &str,
    thread_type: u8,
    display_name: &str,
    avatar_url: Option<&str>,
    send_fn: F,
    current_topic_id: i64,
) -> Result<T>
where
    F: Fn(i64) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    match send_fn(current_topic_id).await {
        Ok(v) => Ok(v),
        Err(err) if is_topic_deleted_error(&err) => {
            eprintln!(
                "[Zalo→TG] Topic {current_topic_id} deleted — removing mapping and recreating for {zalo_id}"
            );
            topics().remove(current_topic_id);
            let new_topic_id =
                get_or_create_topic(zalo_id, thread_type, display_name, avatar_url, true).await?;
            send_fn(new_topic_id).await
        }
        Err(err) => Err(err),
    }
}
