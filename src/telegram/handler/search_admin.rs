use super::text::normalize_phone_search_query;
use super::{command_args, current_zalo_api, thread_reply_opts, val_to_string, zalo_err_code};
use crate::config;
use crate::store::{alias_cache, friends_cache, groups_cache, topics, ZaloFriend, ZaloGroup};
use crate::telegram::api::tg;
use crate::telegram::bot::Ctx;
use crate::util::format::escape_html;
use crate::zalo::app_api::{app_get_received_friend_requests, app_get_sent_friend_requests};
use crate::zalo::zca::models::GroupInviteBoxListParams;
use crate::zalo::zca::ZaloApi;
use chrono::{DateTime, Datelike};
use serde_json::{json, Value};

pub async fn refresh_friends_cache_if_stale(api: &ZaloApi) {
    if friends_cache().is_fresh() {
        return;
    }
    match api.get_all_friends(None, None).await {
        Ok(raw) => {
            let arr = raw
                .as_array()
                .or_else(|| raw.get("data").and_then(|v| v.as_array()));
            if let Some(items) = arr {
                let friends: Vec<ZaloFriend> = items
                    .iter()
                    .filter_map(|f| {
                        let user_id = val_to_string(f.get("userId")?)?;
                        let display_name = f
                            .get("displayName")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let alias = alias_cache().get(&user_id);
                        Some(ZaloFriend {
                            user_id,
                            display_name,
                            alias,
                        })
                    })
                    .collect();
                friends_cache().set(friends);
            }
        }
        Err(err) => crate::log_error!("[/search] getAllFriends failed: {err}"),
    }
}

pub async fn refresh_groups_cache_if_stale(api: &ZaloApi) -> anyhow::Result<()> {
    if groups_cache().is_fresh() {
        return Ok(());
    }
    let raw_groups = api.get_all_groups().await?;
    let group_ids: Vec<String> = raw_groups
        .get("gridVerMap")
        .and_then(|v| v.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();

    if group_ids.is_empty() {
        return Ok(());
    }

    const BATCH: usize = 50;
    let mut all_group_info = Vec::new();
    for chunk in group_ids.chunks(BATCH) {
        if let Ok(info) = api.get_group_info(chunk).await {
            if let Some(map) = info.get("gridInfoMap").and_then(|v| v.as_object()) {
                for (gid, g) in map {
                    let name = g
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let total_member =
                        g.get("totalMember").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                    all_group_info.push(ZaloGroup {
                        group_id: gid.clone(),
                        name,
                        total_member,
                    });
                }
            }
        }
    }
    groups_cache().set(all_group_info);
    Ok(())
}

pub async fn cmd_search(ctx: &Ctx, raw_args: &str) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    let group_id = config::get().telegram.group_id;
    if msg.chat.id != group_id {
        return;
    }
    let reply_opts = thread_reply_opts(msg.message_thread_id);
    let query = command_args(raw_args, ctx).trim();

    if query.is_empty() {
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                group_id,
                "🔍 Cú pháp: <code>/search Tên hoặc số điện thoại</code>\nHỗ trợ cả <code>/search ...</code> lẫn <code>/search@zalo_tele_bridge_bot ...</code>.\nVí dụ số: <code>094.495.3545</code> hoặc <code>094 593 5345</code>.",
                opts,
            )
            .await;
        return;
    }

    let Some(api) = current_zalo_api() else {
        let _ = tg()
            .send_message(group_id, "❌ Zalo chưa kết nối", reply_opts)
            .await;
        return;
    };

    if let Some(phone_query) = normalize_phone_search_query(query) {
        match api.find_user(&phone_query).await {
            Ok(user) => {
                let uid = user.get("uid").and_then(val_to_string);
                let Some(uid) = uid.filter(|s| !s.is_empty()) else {
                    let mut opts = reply_opts;
                    opts["parse_mode"] = json!("HTML");
                    let _ = tg()
                        .send_message(
                            group_id,
                            &format!(
                                "🔍 Không tìm thấy tài khoản Zalo cho số <b>{}</b>.",
                                escape_html(&phone_query)
                            ),
                            opts,
                        )
                        .await;
                    return;
                };
                let display_name = user
                    .get("display_name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        user.get("zalo_name")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                    })
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| format!("Zalo {uid}"));
                let existing_topic = topics().get_topic_by_zalo(&uid, 0);
                let btn_text = if existing_topic.is_some() {
                    format!("👤 {display_name} ✅")
                } else {
                    format!("👤 {display_name}")
                };
                let mut opts = reply_opts;
                opts["parse_mode"] = json!("HTML");
                opts["reply_markup"] = json!({
                    "inline_keyboard": [[{
                        "text": btn_text,
                        "callback_data": format!("sc:{uid}")
                    }]]
                });
                let _ = tg()
                    .send_message(
                        group_id,
                        &format!(
                            "📱 Tìm thấy theo số <b>{}</b>:\n\n✅ = đã có topic • Nhấn để mở nếu đã map, hoặc tạo nếu chưa có",
                            escape_html(&phone_query)
                        ),
                        opts,
                    )
                    .await;
                return;
            }
            Err(err) => {
                crate::log_error!("[/search] findUser failed: {err}");
                let mut opts = reply_opts;
                opts["parse_mode"] = json!("HTML");
                let _ = tg()
                    .send_message(
                        group_id,
                        &format!(
                            "❌ Lỗi tìm số điện thoại <b>{}</b>: {}",
                            escape_html(&phone_query),
                            escape_html(&err.to_string())
                        ),
                        opts,
                    )
                    .await;
                return;
            }
        }
    }

    // Fallback: try username search if query is not a phone number
    if let Ok(user) = api.find_user_by_username(query).await {
        if let Some(uid) = user
            .get("uid")
            .and_then(val_to_string)
            .filter(|s| !s.is_empty())
        {
            let display_name = user
                .get("display_name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    user.get("zalo_name")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                })
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("Zalo {uid}"));
            let existing_topic = topics().get_topic_by_zalo(&uid, 0);
            let btn_text = if existing_topic.is_some() {
                format!("👤 {display_name} ✅")
            } else {
                format!("👤 {display_name}")
            };
            let mut opts = reply_opts;
            opts["parse_mode"] = json!("HTML");
            opts["reply_markup"] = json!({
                "inline_keyboard": [[{
                    "text": btn_text,
                    "callback_data": format!("sc:{uid}")
                }]]
            });
            let _ = tg()
                .send_message(
                    group_id,
                    &format!(
                        "🔍 Tìm thấy theo username <b>{}</b>:\n✅ = đã có topic • Nhấn để mở nếu đã map, hoặc tạo nếu chưa có",
                        escape_html(query)
                    ),
                    opts,
                )
                .await;
            return;
        }
    }

    refresh_friends_cache_if_stale(&api).await;
    if let Err(err) = refresh_groups_cache_if_stale(&api).await {
        crate::log_error!("[/search] getAllGroups failed: {err}");
    }

    let friend_results = friends_cache().search(query, 8);
    let group_results = groups_cache().search(query, 8);

    if friend_results.is_empty() && group_results.is_empty() {
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                group_id,
                &format!(
                    "🔍 Không tìm thấy bạn bè hay nhóm nào có tên chứa \"<b>{}</b>\".",
                    escape_html(query)
                ),
                opts,
            )
            .await;
        return;
    }

    let mut buttons: Vec<Vec<Value>> = Vec::new();
    for f in &friend_results {
        let existing_topic = topics().get_topic_by_zalo(&f.user_id, 0);
        let label = alias_cache().label(&f.user_id, &f.display_name);
        let text = if existing_topic.is_some() {
            format!("👤 {label} ✅")
        } else {
            format!("👤 {label}")
        };
        buttons.push(vec![json!({
            "text": text,
            "callback_data": format!("sc:{}", f.user_id)
        })]);
    }
    for g in &group_results {
        let existing_topic = topics().get_topic_by_zalo(&g.group_id, 1);
        let text = if existing_topic.is_some() {
            format!("👥 {} ({} TV) ✅", g.name, g.total_member)
        } else {
            format!("👥 {} ({} TV)", g.name, g.total_member)
        };
        buttons.push(vec![json!({
            "text": text,
            "callback_data": format!("sg:{}", g.group_id)
        })]);
    }

    let mut parts = vec![
        format!("🔍 Kết quả \"<b>{}</b>\":", escape_html(query)),
        String::new(),
    ];
    if !friend_results.is_empty() {
        parts.push(format!("👤 <b>Bạn bè</b> ({}):", friend_results.len()));
    }
    if !group_results.is_empty() {
        parts.push(format!("👥 <b>Nhóm</b> ({}):", group_results.len()));
    }
    parts.push(String::new());
    parts.push("✅ = đã có topic • Nhấn để mở nếu đã map, hoặc tạo nếu chưa có".to_string());

    let mut opts = reply_opts;
    opts["parse_mode"] = json!("HTML");
    opts["reply_markup"] = json!({ "inline_keyboard": buttons });
    let _ = tg().send_message(group_id, &parts.join("\n"), opts).await;
}

pub async fn cmd_addgroup(ctx: &Ctx) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    let group_id = config::get().telegram.group_id;
    if msg.chat.id != group_id {
        return;
    }
    let reply_opts = thread_reply_opts(msg.message_thread_id);

    let Some(api) = current_zalo_api() else {
        let _ = tg()
            .send_message(group_id, "❌ Zalo chưa kết nối", reply_opts)
            .await;
        return;
    };

    if !groups_cache().is_fresh() {
        let _ = tg()
            .send_message(
                group_id,
                "⏳ Đang tải danh sách nhóm...",
                reply_opts.clone(),
            )
            .await;
        if let Err(err) = refresh_groups_cache_if_stale(&api).await {
            crate::log_error!("[/addgroup] failed: {err}");
            let _ = tg()
                .send_message(group_id, "❌ Không lấy được danh sách nhóm.", reply_opts)
                .await;
            return;
        }
    }

    let mut unmapped: Vec<ZaloGroup> = groups_cache()
        .search("", 50)
        .into_iter()
        .filter(|g| topics().get_topic_by_zalo(&g.group_id, 1).is_none())
        .collect();
    unmapped.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    if unmapped.is_empty() {
        let _ = tg()
            .send_message(group_id, "✅ Tất cả nhóm Zalo đã có topic rồi!", reply_opts)
            .await;
        return;
    }

    let total_unmapped = unmapped.len();
    let buttons: Vec<Vec<Value>> = unmapped
        .into_iter()
        .take(30)
        .map(|g| {
            vec![json!({
                "text": format!("👥 {} ({} TV)", g.name, g.total_member),
                "callback_data": format!("sg:{}", g.group_id)
            })]
        })
        .collect();

    let mut opts = reply_opts;
    opts["parse_mode"] = json!("HTML");
    opts["reply_markup"] = json!({ "inline_keyboard": buttons });
    let _ = tg()
        .send_message(
            group_id,
            &format!("📋 <b>Nhóm chưa có topic</b> ({total_unmapped}):\nNhấn để tạo topic:"),
            opts,
        )
        .await;
}

pub async fn cmd_addfriend(ctx: &Ctx, raw_args: &str) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    let group_id = config::get().telegram.group_id;
    if msg.chat.id != group_id {
        return;
    }
    let reply_opts = thread_reply_opts(msg.message_thread_id);

    let Some(api) = current_zalo_api() else {
        let _ = tg()
            .send_message(group_id, "❌ Zalo chưa kết nối", reply_opts)
            .await;
        return;
    };

    let raw_arg = command_args(raw_args, ctx)
        .split_whitespace()
        .next()
        .unwrap_or("");
    let phone: String = raw_arg
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '+')
        .collect();

    if phone.is_empty() {
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                group_id,
                "⚠️ Dùng: <code>/addfriend &lt;số điện thoại&gt;</code>\nVí dụ: <code>/addfriend 0912345678</code>",
                opts,
            )
            .await;
        return;
    }

    let user = match api.find_user(&phone).await {
        Ok(u) => u,
        Err(err) => {
            crate::log_error!("[/addfriend] {err}");
            let _ = tg()
                .send_message(group_id, "❌ Lỗi tìm kiếm người dùng.", reply_opts)
                .await;
            return;
        }
    };

    let Some(uid) = user
        .get("uid")
        .and_then(val_to_string)
        .filter(|s| !s.is_empty())
    else {
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                group_id,
                &format!(
                    "❌ Không tìm thấy người dùng với SĐT <code>{}</code>",
                    escape_html(&phone)
                ),
                opts,
            )
            .await;
        return;
    };

    let name = user
        .get("display_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            user.get("zalo_name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("UID {uid}"));

    let status = api.get_friend_request_status(&uid).await.ok();
    let is_truthy = |key: &str| -> bool {
        status
            .as_ref()
            .and_then(|s| s.get(key))
            .map(|v| {
                v.as_i64()
                    .map(|n| n != 0)
                    .or_else(|| v.as_bool())
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    };

    let status_line = if is_truthy("is_friend") {
        "✅ Đã là bạn bè"
    } else if is_truthy("is_requesting") {
        "⏳ Đang chờ họ chấp nhận"
    } else if is_truthy("is_requested") {
        "📩 Họ đang chờ bạn chấp nhận"
    } else {
        ""
    };

    let mut opts = reply_opts;
    opts["parse_mode"] = json!("HTML");
    if status_line.is_empty() {
        opts["reply_markup"] = json!({
            "inline_keyboard": [[{
                "text": format!("➕ Kết bạn với {name}"),
                "callback_data": format!("af:{uid}")
            }]]
        });
    }

    let status_suffix = if status_line.is_empty() {
        String::new()
    } else {
        format!("\n{status_line}")
    };
    let _ = tg()
        .send_message(
            group_id,
            &format!(
                "👤 <b>{}</b>\n📱 {}{}",
                escape_html(&name),
                escape_html(&phone),
                status_suffix
            ),
            opts,
        )
        .await;
}

pub async fn build_friend_requests_message(page: usize) -> anyhow::Result<(String, Option<Value>)> {
    let api = current_zalo_api().ok_or_else(|| anyhow::anyhow!("Zalo chưa kết nối"))?;

    let (mut sent_reqs, mut recv_recommends, group_invites) = tokio::join!(
        app_get_sent_friend_requests(500, 0),
        app_get_received_friend_requests(500, 0),
        api.get_group_invite_box_list(Some(GroupInviteBoxListParams {
            count: Some(100),
            ..Default::default()
        }))
    );

    if sent_reqs.is_empty() {
        if let Ok(raw) = api.get_sent_friend_request().await {
            if let Some(obj) = raw.as_object() {
                for (k, v) in obj {
                    sent_reqs.insert(k.clone(), v.clone());
                }
            }
        }
    }

    if recv_recommends.is_empty() {
        if let Ok(raw) = api.get_friend_recommendations().await {
            if let Some(items) = raw.get("recommItems").and_then(|v| v.as_array()) {
                recv_recommends = items.clone();
            }
        }
    }

    let received_reqs: Vec<Value> = recv_recommends
        .into_iter()
        .filter(|item| {
            let rt_data = item
                .pointer("/dataInfo/recommType")
                .and_then(|v| v.as_i64());
            let rt_top = item.get("recommType").and_then(|v| v.as_i64());
            rt_data == Some(2) || rt_top == Some(2)
        })
        .map(|item| item.get("dataInfo").cloned().unwrap_or(item))
        .collect();

    let sent_list: Vec<Value> = sent_reqs.into_values().collect();
    let invites: Vec<Value> = group_invites
        .ok()
        .and_then(|v| v.get("invitations").and_then(|a| a.as_array()).cloned())
        .unwrap_or_default();

    enum ReqItem {
        Recv(Value),
        Sent(Value),
        Group(Value),
    }

    let mut all_items = Vec::new();
    for d in received_reqs {
        all_items.push(ReqItem::Recv(d));
    }
    for d in sent_list {
        all_items.push(ReqItem::Sent(d));
    }
    for d in invites {
        all_items.push(ReqItem::Group(d));
    }

    if all_items.is_empty() {
        return Ok(("✅ Không có lời mời nào đang chờ.".to_string(), None));
    }

    const PAGE_SIZE: usize = 10;
    let total_pages = all_items.len().div_ceil(PAGE_SIZE);
    let safe_page = page.min(total_pages.saturating_sub(1));
    let start = safe_page * PAGE_SIZE;
    let end = (start + PAGE_SIZE).min(all_items.len());
    let paged = &all_items[start..end];

    let mut parts = vec![format!(
        "📋 <b>Danh sách lời mời (Trang {}/{})</b>\n",
        safe_page + 1,
        total_pages
    )];
    let mut inline_keyboards: Vec<Vec<Value>> = Vec::new();

    let paged_recv: Vec<&Value> = paged
        .iter()
        .filter_map(|i| match i {
            ReqItem::Recv(v) => Some(v),
            _ => None,
        })
        .collect();
    if !paged_recv.is_empty() {
        parts.push("📥 <b>Nhận được:</b>".to_string());
        for u in paged_recv {
            let uid = u.get("userId").and_then(val_to_string).unwrap_or_default();
            let raw_name = u
                .get("displayName")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    u.get("zaloName")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or(&uid);
            let msg_text = u
                .pointer("/recommInfo/message")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|m| format!(" — \"{}\"", escape_html(m)))
                .unwrap_or_default();
            parts.push(format!("• {}{}", escape_html(raw_name), msg_text));
            inline_keyboards.push(vec![json!({
                "text": format!("✅ Chấp nhận {raw_name}"),
                "callback_data": format!("afr:{uid}")
            })]);
        }
    }

    let paged_sent: Vec<&Value> = paged
        .iter()
        .filter_map(|i| match i {
            ReqItem::Sent(v) => Some(v),
            _ => None,
        })
        .collect();
    if !paged_sent.is_empty() {
        parts.push("\n📤 <b>Đã gửi:</b>".to_string());
        for u in paged_sent {
            let uid = u.get("userId").and_then(val_to_string).unwrap_or_default();
            let raw_name = u
                .get("displayName")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| u.get("zaloName").and_then(|v| v.as_str()))
                .unwrap_or(&uid);
            let name = escape_html(raw_name);
            let msg_text = u
                .pointer("/fReqInfo/message")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|m| format!(" — \"{}\"", escape_html(m)))
                .unwrap_or_default();
            parts.push(format!("• {name}{msg_text}"));
            inline_keyboards.push(vec![json!({
                "text": format!("❌ Thu hồi lời mời {name}"),
                "callback_data": format!("ufr:{uid}")
            })]);
        }
    }

    let paged_group: Vec<&Value> = paged
        .iter()
        .filter_map(|i| match i {
            ReqItem::Group(v) => Some(v),
            _ => None,
        })
        .collect();
    if !paged_group.is_empty() {
        parts.push("\n📬 <b>Nhóm:</b>".to_string());
        for inv in paged_group {
            let g = inv.get("groupInfo").unwrap_or(&Value::Null);
            let gid = g.get("groupId").and_then(val_to_string).unwrap_or_default();
            let gname = g.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let total_member = g.get("totalMember").and_then(|v| v.as_u64()).unwrap_or(0);
            let inviter = inv
                .pointer("/inviterInfo/dName")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let exp_ts = inv
                .get("expiredTs")
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                })
                .unwrap_or(0);
            let exp = DateTime::from_timestamp(exp_ts, 0)
                .map(|dt| format!("{}/{}/{}", dt.day(), dt.month(), dt.year()))
                .unwrap_or_default();
            parts.push(format!(
                "• 👥 <b>{}</b> ({total_member} TV)\n  Mời bởi: {} · HH: {exp}",
                escape_html(gname),
                escape_html(inviter)
            ));
            inline_keyboards.push(vec![json!({
                "text": format!("✅ Tham gia {gname}"),
                "callback_data": format!("jgi:{gid}")
            })]);
        }
    }

    let mut nav_buttons = Vec::new();
    if safe_page > 0 {
        nav_buttons.push(json!({
            "text": "⬅️ Trang trước",
            "callback_data": format!("frq_pg:{}", safe_page - 1)
        }));
    }
    if safe_page + 1 < total_pages {
        nav_buttons.push(json!({
            "text": "Trang sau ➡️",
            "callback_data": format!("frq_pg:{}", safe_page + 1)
        }));
    }
    if !nav_buttons.is_empty() {
        inline_keyboards.push(nav_buttons);
    }

    let markup = if inline_keyboards.is_empty() {
        None
    } else {
        Some(json!({ "inline_keyboard": inline_keyboards }))
    };
    Ok((parts.join("\n"), markup))
}

pub async fn cmd_friendrequests(ctx: &Ctx) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    let group_id = config::get().telegram.group_id;
    if msg.chat.id != group_id {
        return;
    }
    let reply_opts = thread_reply_opts(msg.message_thread_id);

    match build_friend_requests_message(0).await {
        Ok((text, reply_markup)) => {
            let mut opts = reply_opts;
            opts["parse_mode"] = json!("HTML");
            if let Some(rm) = reply_markup {
                opts["reply_markup"] = rm;
            }
            let _ = tg().send_message(group_id, &text, opts).await;
        }
        Err(err) => {
            crate::log_error!("[/friendrequests] {err}");
            let _ = tg()
                .send_message(group_id, "❌ Lỗi lấy danh sách lời mời.", reply_opts)
                .await;
        }
    }
}

pub async fn cmd_joingroup(ctx: &Ctx, raw_args: &str) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    let group_id = config::get().telegram.group_id;
    if msg.chat.id != group_id {
        return;
    }
    let reply_opts = thread_reply_opts(msg.message_thread_id);

    let Some(api) = current_zalo_api() else {
        let _ = tg()
            .send_message(group_id, "❌ Zalo chưa kết nối", reply_opts)
            .await;
        return;
    };

    let link = command_args(raw_args, ctx)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim();
    if link.is_empty() {
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                group_id,
                "⚠️ Dùng: <code>/joingroup &lt;link nhóm Zalo&gt;</code>",
                opts,
            )
            .await;
        return;
    }

    let mut group_name: Option<String> = None;
    let mut total_member: Option<u64> = None;
    if let Ok(link_info) = api.get_group_link_info(link).await {
        group_name = link_info
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        total_member = link_info.get("totalMember").and_then(|v| v.as_u64());
    }

    match api.join_group_link(link).await {
        Ok(_) => {
            let member_text = total_member
                .filter(|&n| n > 0)
                .map(|n| format!(" ({n} TV)"))
                .unwrap_or_default();
            let text = match group_name {
                Some(ref name) => {
                    format!(
                        "✅ Đã tham gia nhóm <b>{}</b>{member_text}!",
                        escape_html(name)
                    )
                }
                None => "✅ Đã gửi yêu cầu tham gia nhóm thành công!".to_string(),
            };
            let mut opts = reply_opts;
            opts["parse_mode"] = json!("HTML");
            let _ = tg().send_message(group_id, &text, opts).await;
            groups_cache().set(Vec::new());
        }
        Err(err) => {
            let err_code = zalo_err_code(&err);
            let err_msg = err.to_string();
            crate::log_error!("[/joingroup] {err_msg}");
            if err_code == Some(178) || err_msg.contains("178") {
                let _ = tg()
                    .send_message(
                        group_id,
                        "⚠️ Bạn đã là thành viên nhóm này rồi.",
                        reply_opts,
                    )
                    .await;
            } else if err_code == Some(240)
                || err_msg.to_ascii_lowercase().contains("waiting")
                || err_msg.contains("240")
            {
                let _ = tg()
                    .send_message(
                        group_id,
                        "⏳ Nhóm yêu cầu duyệt thành viên. Yêu cầu tham gia đã được gửi — chờ admin duyệt.",
                        reply_opts,
                    )
                    .await;
            } else {
                let _ = tg()
                    .send_message(
                        group_id,
                        "❌ Không thể tham gia nhóm. Link có thể đã hết hạn hoặc không hợp lệ.",
                        reply_opts,
                    )
                    .await;
            }
        }
    }
}

pub async fn cmd_leavegroup(ctx: &Ctx) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    let group_id = config::get().telegram.group_id;
    if msg.chat.id != group_id {
        return;
    }
    let reply_opts = thread_reply_opts(msg.message_thread_id);

    let Some(tid) = msg.message_thread_id else {
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                group_id,
                "⚠️ Hãy gửi lệnh này <b>trong topic của nhóm</b> muốn rời.",
                opts,
            )
            .await;
        return;
    };

    let Some(entry) = topics().get_entry_by_topic(tid) else {
        let _ = tg()
            .send_message(group_id, "❌ Topic này không phải nhóm Zalo.", reply_opts)
            .await;
        return;
    };
    if entry.r#type != 1 {
        let _ = tg()
            .send_message(group_id, "❌ Topic này không phải nhóm Zalo.", reply_opts)
            .await;
        return;
    }

    if current_zalo_api().is_none() {
        let _ = tg()
            .send_message(group_id, "❌ Zalo chưa kết nối", reply_opts)
            .await;
        return;
    }

    let mut opts = reply_opts;
    opts["parse_mode"] = json!("HTML");
    opts["reply_markup"] = json!({
        "inline_keyboard": [[
            { "text": "✅ Rời nhóm", "callback_data": format!("lg:{tid}") },
            { "text": "❌ Huỷ", "callback_data": "lg:cancel" }
        ]]
    });
    let _ = tg()
        .send_message(
            group_id,
            &format!(
                "⚠️ Bạn chắc muốn rời nhóm <b>{}</b>?\nBot sẽ rời nhóm Zalo và xoá topic này.",
                escape_html(&entry.name)
            ),
            opts,
        )
        .await;
}
