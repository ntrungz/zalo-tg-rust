use super::{
    command_args, current_zalo_api, has_restart_supervisor, is_telegram_group_admin,
    require_telegram_operator, thread_reply_opts, uptime_hms,
};
use crate::config;
use crate::store::{alias_cache, mark_recalled, msg_store, sent_msg_store, topics};
use crate::telegram::api::tg;
use crate::telegram::bot::Ctx;
use crate::telegram::setup_wizard::{has_active_setup, start_setup_wizard};
use crate::updater::trigger_update_check;
use crate::util::format::escape_html;
use crate::zalo::app_api::{app_get_group_info, app_get_group_members_info, load_app_session};
use crate::zalo::auto_reply::{
    get_auto_reply_state, set_auto_reply_enabled, AUTO_REPLY_COOLDOWN_MIN, AUTO_REPLY_MAX_PER_HOUR,
};
use crate::zalo::handler::{replay_history_messages, request_group_history};
use crate::zalo::types::msg_types;
use crate::zalo::zca::models::{ThreadType, UndoOptions};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::process::Command;

pub fn admin_back_markup() -> Value {
    json!({
        "inline_keyboard": [[{ "text": "◀️ Quay lại", "callback_data": "admin:menu" }]]
    })
}

pub fn admin_menu_markup() -> Value {
    json!({
        "inline_keyboard": [
            [{ "text": "📊 Trạng thái", "callback_data": "admin:status" }],
            [{ "text": "🗄 Dung lượng cache", "callback_data": "admin:cache" }],
            [{ "text": "🔍 Tra mapping", "callback_data": "admin:lookup" }],
            [{ "text": "↩️ Đóng", "callback_data": "admin:close" }]
        ]
    })
}

pub async fn cmd_restart(ctx: &Ctx) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    if msg.chat.id != config::get().telegram.group_id {
        return;
    }
    let reply_opts = thread_reply_opts(msg.message_thread_id);
    let Some(from) = ctx.from() else { return };
    if !is_telegram_group_admin(from.id).await {
        let _ = ctx
            .reply(
                "⛔ Chỉ admin Telegram mới có thể khởi động lại bridge.",
                reply_opts,
            )
            .await;
        return;
    }
    if !has_restart_supervisor() {
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = ctx
            .reply(
                "⚠️ Không có process supervisor. Hãy chạy bridge bằng <code>./run.sh</code> rồi thử lại; nếu tiếp tục, lệnh này sẽ chỉ tắt bot.",
                opts,
            )
            .await;
        return;
    }
    let mut opts = reply_opts;
    opts["reply_markup"] = json!({
        "inline_keyboard": [[
            { "text": "🔄 Khởi động lại", "callback_data": format!("restart:confirm:{}", from.id) },
            { "text": "❌ Huỷ", "callback_data": format!("restart:cancel:{}", from.id) }
        ]]
    });
    let _ = ctx
        .reply("⚠️ Khởi động lại bridge? Bot sẽ gián đoạn vài giây.", opts)
        .await;
}

pub async fn cmd_setup(ctx: &Ctx) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    if msg.chat.id != config::get().telegram.group_id {
        return;
    }
    let thread_id = msg.message_thread_id;
    let reply_opts = thread_reply_opts(thread_id);
    let Some(from) = ctx.from() else { return };

    if !is_telegram_group_admin(from.id).await {
        let _ = ctx
            .reply(
                "⛔ Chỉ admin Telegram mới có thể cấu hình bridge.",
                reply_opts,
            )
            .await;
        return;
    }
    if has_active_setup(from.id) {
        let _ = ctx
            .reply(
                "⚙️ Đang có phiên cấu hình — hoàn tất nó trước (hoặc bấm Huỷ).",
                reply_opts,
            )
            .await;
        return;
    }
    let _ = ctx
        .reply(
            "⚙️ Bắt đầu cấu hình bridge. Trả lời từng bước — các biến boolean dùng nút bấm, các biến khác nhập tin nhắn trong nhóm.",
            reply_opts,
        )
        .await;

    let chat_id = msg.chat.id;
    start_setup_wizard(from.id, thread_id, move |text, extra| async move {
        let mut merged = extra;
        if let Some(tid) = thread_id {
            merged["message_thread_id"] = json!(tid);
        }
        let _ = tg().send_message(chat_id, &text, merged).await;
    });
}

pub async fn cmd_topic(ctx: &Ctx, raw_args: &str) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    let group_id = config::get().telegram.group_id;
    if msg.chat.id != group_id {
        return;
    }
    let topic_id = msg.message_thread_id;
    let reply_opts = thread_reply_opts(topic_id);
    let arg = command_args(raw_args, ctx)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    if arg.is_empty() || arg == "list" {
        let all = topics().all();
        if all.is_empty() {
            let _ = tg()
                .send_message(group_id, "📭 Chưa có topic nào.", reply_opts)
                .await;
            return;
        }
        let lines: Vec<String> = all
            .iter()
            .map(|e| {
                format!(
                    "• <b>{}</b> — topicId={}, zaloId={}, type={}",
                    escape_html(&e.name),
                    e.topic_id,
                    e.zalo_id,
                    if e.r#type == 1 { "group" } else { "dm" }
                )
            })
            .collect();
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                group_id,
                &format!(
                    "📋 <b>Bridge topics</b> ({}):\n{}",
                    all.len(),
                    lines.join("\n")
                ),
                opts,
            )
            .await;
        return;
    }

    let Some(tid) = topic_id else {
        let _ = tg()
            .send_message(
                group_id,
                "⚠️ Lệnh này phải được gửi trong một topic cụ thể.",
                reply_opts,
            )
            .await;
        return;
    };

    if arg == "info" {
        let Some(entry) = topics().get_entry_by_topic(tid) else {
            let _ = tg()
                .send_message(group_id, "❌ Topic này chưa được map.", reply_opts)
                .await;
            return;
        };
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                group_id,
                &format!(
                    "ℹ️ <b>{}</b>\nzaloId: <code>{}</code>\ntype: {}",
                    escape_html(&entry.name),
                    escape_html(&entry.zalo_id),
                    if entry.r#type == 1 { "group" } else { "dm" }
                ),
                opts,
            )
            .await;
        return;
    }

    if arg == "delete" {
        let Some(removed) = topics().remove(tid) else {
            let _ = tg()
                .send_message(group_id, "❌ Topic này chưa được map.", reply_opts)
                .await;
            return;
        };
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                group_id,
                &format!(
                    "🗑️ Đã xoá mapping: <b>{}</b> (zaloId={})",
                    escape_html(&removed.name),
                    escape_html(&removed.zalo_id)
                ),
                opts,
            )
            .await;
        return;
    }

    let mut opts = reply_opts;
    opts["parse_mode"] = json!("HTML");
    let _ = tg()
        .send_message(
            group_id,
            "❓ Dùng: <code>/topic list</code> | <code>/topic info</code> | <code>/topic delete</code>",
            opts,
        )
        .await;
}

pub async fn cmd_group_info(ctx: &Ctx, raw_args: &str, force_all: bool) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    let tg_group_id = config::get().telegram.group_id;
    if msg.chat.id != tg_group_id {
        return;
    }
    let topic_id = msg.message_thread_id;
    let reply_opts = thread_reply_opts(topic_id);

    let Some(tid) = topic_id else {
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                tg_group_id,
                "⚠️ Hãy gửi <code>/group_info</code> trong topic của nhóm Zalo cần xem.",
                opts,
            )
            .await;
        return;
    };

    let Some(entry) = topics().get_entry_by_topic(tid) else {
        let _ = tg()
            .send_message(
                tg_group_id,
                "❌ Topic này không phải nhóm Zalo.",
                reply_opts,
            )
            .await;
        return;
    };
    if entry.r#type != 1 {
        let _ = tg()
            .send_message(
                tg_group_id,
                "❌ Topic này không phải nhóm Zalo.",
                reply_opts,
            )
            .await;
        return;
    }

    let Some(api) = current_zalo_api() else {
        let _ = tg()
            .send_message(tg_group_id, "❌ Zalo chưa kết nối", reply_opts)
            .await;
        return;
    };

    let args_str = command_args(raw_args, ctx);
    let show_all = force_all
        || args_str
            .split_whitespace()
            .any(|w| w.eq_ignore_ascii_case("all"));
    let zalo_group_id = entry.zalo_id.clone();

    let mut group_name_opt: Option<String> = None;
    let mut total_member_opt: Option<usize> = None;
    let mut known_names: HashMap<String, String> = HashMap::new();
    let mut member_uids: Vec<String> = Vec::new();
    let mut seen_uids: HashSet<String> = HashSet::new();

    let mut push_uid = |raw: &str| {
        let uid = raw.split('_').next().unwrap_or("").trim();
        if !uid.is_empty() && seen_uids.insert(uid.to_string()) {
            member_uids.push(uid.to_string());
        }
    };

    let mut found_group_data = false;
    if let Some(app_data) = app_get_group_info(&zalo_group_id).await {
        found_group_data = true;
        group_name_opt = app_data.name;
        total_member_opt = app_data.total_member;
        for uid in &app_data.member_ids {
            push_uid(uid);
        }
    } else {
        match api.get_group_info(&[zalo_group_id.clone()]).await {
            Ok(info) => {
                if let Some(g) = info.pointer(&format!("/gridInfoMap/{zalo_group_id}")) {
                    found_group_data = true;
                    group_name_opt = g
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    total_member_opt = g
                        .get("totalMember")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize);
                    if let Some(mems) = g.get("currentMems").and_then(|v| v.as_array()) {
                        for m in mems {
                            let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            let name = m
                                .get("dName")
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    m.get("zaloName")
                                        .and_then(|v| v.as_str())
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                });
                            if !id.is_empty() {
                                if let Some(n) = name {
                                    known_names.insert(id.to_string(), n.to_string());
                                }
                            }
                        }
                    }
                    if let Some(mem_ver) = g.get("memVerList").and_then(|v| v.as_array()) {
                        for v in mem_ver {
                            if let Some(s) = v.as_str() {
                                push_uid(s);
                            }
                        }
                    }
                }
            }
            Err(err) => {
                crate::log_error!("[/group_info] {err}");
                let mut opts = reply_opts;
                opts["parse_mode"] = json!("HTML");
                let _ = tg()
                    .send_message(
                        tg_group_id,
                        &format!(
                            "❌ Lỗi lấy thông tin nhóm: {}",
                            escape_html(&err.to_string())
                        ),
                        opts,
                    )
                    .await;
                return;
            }
        }
    }

    if !found_group_data {
        let _ = tg()
            .send_message(
                tg_group_id,
                "❌ Không lấy được thông tin nhóm từ Zalo API. Có thể session hết hạn hoặc Zalo đang giới hạn request.",
                reply_opts,
            )
            .await;
        return;
    }

    let missing_uids: Vec<String> = member_uids
        .iter()
        .filter(|uid| !known_names.contains_key(*uid))
        .cloned()
        .collect();
    if !missing_uids.is_empty() {
        if let Some(app_names) = app_get_group_members_info(&missing_uids).await {
            for (uid, name) in app_names {
                if !name.trim().is_empty() {
                    known_names.insert(uid, name);
                }
            }
        }
    }

    struct MemberRow {
        uid: String,
        name: String,
        profile_name: Option<String>,
        is_alias: bool,
    }

    let mut members: Vec<MemberRow> = member_uids
        .iter()
        .map(|uid| {
            let profile_name = known_names.get(uid).cloned();
            let alias = alias_cache()
                .get(uid)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let is_alias = alias.is_some();
            let name = alias
                .or_else(|| profile_name.clone())
                .unwrap_or_else(|| uid.clone());
            MemberRow {
                uid: uid.clone(),
                name,
                profile_name,
                is_alias,
            }
        })
        .collect();

    members.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });

    let group_name = group_name_opt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&entry.name);
    let total_member = total_member_opt.unwrap_or(member_uids.len());
    let resolved_count = members.iter().filter(|m| m.name != m.uid).count();
    let display_limit = if show_all { members.len() } else { 120 };
    let visible_count = members.len().min(display_limit);

    let mut header_lines = vec![
        format!("👥 <b>{}</b>", escape_html(group_name)),
        format!("Zalo ID: <code>{}</code>", escape_html(&zalo_group_id)),
        format!("Thành viên: <b>{total_member}</b>"),
        format!(
            "Đọc được tên: <b>{resolved_count}/{}</b>",
            member_uids.len()
        ),
    ];

    if total_member > 0 && member_uids.len() < total_member {
        header_lines.push(String::new());
        header_lines.push(format!(
            "⚠️ Nhóm đã bật chế độ ẩn danh sách thành viên. Web API chỉ trả {}/{} người. Gõ <b>/loginapp</b> để đăng nhập App API rồi thử lại.",
            member_uids.len(),
            total_member
        ));
    }
    if !show_all && members.len() > display_limit {
        header_lines.push(String::new());
        header_lines.push(format!(
            "ℹ️ Đang hiện {display_limit}/{} người. Gõ <code>/group_info all</code> để xem hết.",
            members.len()
        ));
    }

    let lines: Vec<String> = members[..visible_count]
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            let suffix = if m.name == m.uid {
                format!(" <code>{}</code>", escape_html(&m.uid))
            } else if m.is_alias {
                match &m.profile_name {
                    Some(pn) if pn != &m.name => format!(" <i>({})</i>", escape_html(pn)),
                    _ => String::new(),
                }
            } else {
                String::new()
            };
            format!("{}. {}{suffix}", idx + 1, escape_html(&m.name))
        })
        .collect();

    let mut html_opts = reply_opts;
    html_opts["parse_mode"] = json!("HTML");

    if lines.is_empty() {
        let _ = tg()
            .send_message(
                tg_group_id,
                &format!(
                    "{}\n\n⚠️ Zalo API không trả danh sách UID thành viên cho nhóm này.",
                    header_lines.join("\n")
                ),
                html_opts,
            )
            .await;
        return;
    }

    let mut chunk = format!("{}\n\n<b>Danh sách:</b>", header_lines.join("\n"));
    for line in lines {
        let next = format!("{chunk}\n{line}");
        if next.chars().count() > 3500 {
            let _ = tg()
                .send_message(tg_group_id, &chunk, html_opts.clone())
                .await;
            chunk = line;
        } else {
            chunk = next;
        }
    }
    if !chunk.is_empty() {
        let _ = tg().send_message(tg_group_id, &chunk, html_opts).await;
    }
}

pub async fn cmd_history(ctx: &Ctx, raw_args: &str) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    let group_id = config::get().telegram.group_id;
    if msg.chat.id != group_id {
        return;
    }
    let topic_id = msg.message_thread_id;
    let reply_opts = thread_reply_opts(topic_id);

    let Some(tid) = topic_id else {
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                group_id,
                "⚠️ Hãy gửi <code>/history</code> trong topic của nhóm Zalo cần lấy lịch sử.",
                opts,
            )
            .await;
        return;
    };

    let Some(entry) = topics().get_entry_by_topic(tid) else {
        let _ = tg()
            .send_message(group_id, "❌ Topic này chưa được map.", reply_opts)
            .await;
        return;
    };
    if entry.r#type != 1 {
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                group_id,
                "⚠️ Zalo chỉ cho lấy lịch sử của <b>nhóm</b>. Tin nhắn riêng (DM) cũ không lấy được qua API.",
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

    let arg = command_args(raw_args, ctx)
        .split_whitespace()
        .next()
        .unwrap_or("");
    let count = arg
        .parse::<usize>()
        .ok()
        .filter(|&n| n > 0)
        .unwrap_or(30)
        .min(50);

    let _ = tg()
        .send_message(
            group_id,
            &format!("⏳ Đang lấy {count} tin nhắn gần nhất của nhóm..."),
            reply_opts.clone(),
        )
        .await;

    match request_group_history(&api, &entry.zalo_id, count).await {
        Ok(msgs) => {
            if msgs.is_empty() {
                let _ = tg()
                    .send_message(group_id, "ℹ️ Không có tin nhắn lịch sử nào.", reply_opts)
                    .await;
                return;
            }
            let mut sorted: Vec<_> = msgs
                .into_iter()
                .filter(|m| m.data.msg_type.as_deref() != Some(msg_types::POLL))
                .collect();
            sorted.sort_by_key(|m| m.data.ts.parse::<i64>().unwrap_or(0));
            let replayed = replay_history_messages(sorted, 250).await;
            let _ = tg()
                .send_message(
                    group_id,
                    &format!(
                        "✅ Đã nạp {replayed} tin nhắn lịch sử (tin đã đồng bộ sẽ tự bỏ qua)."
                    ),
                    reply_opts,
                )
                .await;
        }
        Err(err) => {
            crate::log_error!("[/history] {err}");
            let mut opts = reply_opts;
            opts["parse_mode"] = json!("HTML");
            let _ = tg()
                .send_message(
                    group_id,
                    &format!("❌ Lỗi lấy lịch sử: {}", escape_html(&err.to_string())),
                    opts,
                )
                .await;
        }
    }
}

pub async fn cmd_autoreply(ctx: &Ctx, raw_args: &str) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    let group_id = config::get().telegram.group_id;
    if msg.chat.id != group_id {
        return;
    }
    if !require_telegram_operator(ctx, "thay đổi auto-reply").await {
        return;
    }
    let reply_opts = thread_reply_opts(msg.message_thread_id);
    let rest = command_args(raw_args, ctx).trim();
    let mut parts = rest.split_whitespace();
    let sub_cmd = parts.next().unwrap_or("").to_ascii_lowercase();
    let msg_body: String = parts.collect::<Vec<_>>().join(" ");

    if sub_cmd.is_empty() || sub_cmd == "status" {
        let s = get_auto_reply_state();
        let body = if s.message.is_empty() {
            "Chưa đặt nội dung.".to_string()
        } else {
            format!("Nội dung: <i>{}</i>", escape_html(&s.message))
        };
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                group_id,
                &format!(
                    "🤖 <b>Auto-reply</b>: {}\n{}\n\nDùng:\n<code>/autoreply on &lt;nội dung&gt;</code>\n<code>/autoreply off</code>",
                    if s.enabled { "🟢 BẬT" } else { "🔴 TẮT" },
                    body
                ),
                opts,
            )
            .await;
        return;
    }

    if sub_cmd == "off" {
        set_auto_reply_enabled(false, None);
        let _ = tg()
            .send_message(group_id, "🔴 Đã TẮT auto-reply.", reply_opts)
            .await;
        return;
    }

    if sub_cmd == "on" {
        let existing = get_auto_reply_state().message;
        let message = if !msg_body.trim().is_empty() {
            msg_body.trim().to_string()
        } else {
            existing
        };
        if message.is_empty() {
            let mut opts = reply_opts;
            opts["parse_mode"] = json!("HTML");
            let _ = tg()
                .send_message(
                    group_id,
                    "⚠️ Cần nội dung. Ví dụ: <code>/autoreply on Mình đang bận, sẽ trả lời sau nhé!</code>",
                    opts,
                )
                .await;
            return;
        }
        set_auto_reply_enabled(true, Some(&message));
        let mut opts = reply_opts;
        opts["parse_mode"] = json!("HTML");
        let _ = tg()
            .send_message(
                group_id,
                &format!(
                    "🟢 Đã BẬT auto-reply.\nNội dung: <i>{}</i>\n\n<i>Chỉ tự trả lời tin nhắn riêng (DM), mỗi người tối đa 1 lần / {} phút (toàn hệ thống tối đa {} tin/giờ).</i>",
                    escape_html(&message),
                    AUTO_REPLY_COOLDOWN_MIN,
                    AUTO_REPLY_MAX_PER_HOUR
                ),
                opts,
            )
            .await;
        return;
    }

    let mut opts = reply_opts;
    opts["parse_mode"] = json!("HTML");
    let _ = tg()
        .send_message(
            group_id,
            "❓ Dùng: <code>/autoreply on &lt;nội dung&gt;</code> | <code>/autoreply off</code> | <code>/autoreply status</code>",
            opts,
        )
        .await;
}

pub async fn cmd_recall(ctx: &Ctx) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    if msg.chat.id != config::get().telegram.group_id {
        return;
    }
    let Some(api) = current_zalo_api() else {
        let _ = ctx.reply("❌ Zalo chưa kết nối", json!({})).await;
        return;
    };
    let Some(reply_to) = msg.reply_to_message.as_ref() else {
        let _ = ctx
            .reply(
                "ℹ️ Reply vào tin nhắn mình đã gửi rồi gõ /recall",
                json!({}),
            )
            .await;
        return;
    };

    if let Some(sent) = sent_msg_store().get(reply_to.message_id) {
        let zalo_thread_type = if sent.thread_type == 1 {
            ThreadType::Group
        } else {
            ThreadType::User
        };
        let mut recalled = 0usize;
        for mid in &sent.msg_ids {
            if let Err(err) = api
                .undo(
                    UndoOptions {
                        msg_id: mid.clone(),
                        cli_msg_id: "0".to_string(),
                    },
                    &sent.zalo_id,
                    zalo_thread_type,
                )
                .await
            {
                crate::log_error!("[TG→Zalo] Recall error: {err}");
                let _ = ctx
                    .reply(&format!("❌ Thu hồi thất bại: {err}"), json!({}))
                    .await;
                return;
            }
            mark_recalled(mid);
            recalled += 1;
        }
        crate::log_info!(
            "[TG→Zalo] Recall {} msgIds={:?} zaloId={}",
            recalled,
            sent.msg_ids,
            sent.zalo_id
        );
        let _ = ctx
            .reply(
                &format!("✅ Đã thu hồi {recalled} tin nhắn trên Zalo"),
                json!({}),
            )
            .await;
        return;
    }

    let Some(quote) = msg_store().get_quote(reply_to.message_id) else {
        let _ = ctx
            .reply(
                "❌ Không tìm thấy tin nhắn đã gửi (chỉ thu hồi được tin mình gửi từ Telegram hoặc tin từ Zalo đã forward)",
                json!({}),
            )
            .await;
        return;
    };

    let zalo_thread_type = if quote.thread_type == 1 {
        ThreadType::Group
    } else {
        ThreadType::User
    };
    let cli_id = if quote.cli_msg_id.is_empty() {
        "0".to_string()
    } else {
        quote.cli_msg_id.clone()
    };
    match api
        .undo(
            UndoOptions {
                msg_id: quote.msg_id.clone(),
                cli_msg_id: cli_id,
            },
            &quote.zalo_id,
            zalo_thread_type,
        )
        .await
    {
        Ok(_) => {
            mark_recalled(&quote.msg_id);
            crate::log_info!(
                "[TG→Zalo] Recall msgId={} zaloId={} (Zalo→TG)",
                quote.msg_id,
                quote.zalo_id
            );
            let _ = ctx
                .reply("✅ Đã thu hồi tin nhắn trên Zalo", json!({}))
                .await;
        }
        Err(err) => {
            crate::log_error!("[TG→Zalo] Recall error (Zalo→TG): {err}");
            let _ = ctx
                .reply(&format!("❌ Thu hồi thất bại: {err}"), json!({}))
                .await;
        }
    }
}

async fn get_local_api_status(server_url: &str) -> String {
    let mut lines = Vec::new();

    // 1. Ping HTTP
    let mut http_ok = false;
    let mut http_ms: i64 = -1;
    let ping_url = format!("{}/", server_url.trim_end_matches('/'));
    if let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()
    {
        let t0 = Instant::now();
        if let Ok(resp) = client.get(&ping_url).send().await {
            http_ms = t0.elapsed().as_millis() as i64;
            http_ok = resp.status().as_u16() < 500;
        }
    }
    if http_ok {
        lines.push(format!("🟢 HTTP: <b>online</b> ({http_ms} ms)"));
    } else {
        lines.push("🔴 HTTP: <b>offline / ECONNREFUSED</b>".to_string());
    }

    // 2. Process info via pgrep
    let mut found_pid = None;
    if let Ok(out) = Command::new("pgrep")
        .args(["-a", "telegram-bot-api"])
        .output()
        .await
    {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if let Some(pid) = stdout.trim().split_whitespace().next() {
                found_pid = Some(pid.to_string());
            }
        }
    }
    if let Some(pid) = found_pid {
        lines.push(format!("⚙️ PID: <code>{}</code>", escape_html(&pid)));
        if let Ok(mem) = Command::new("ps")
            .args(["-p", &pid, "-o", "rss="])
            .output()
            .await
        {
            if mem.status.success() {
                if let Ok(kb) = String::from_utf8_lossy(&mem.stdout).trim().parse::<f64>() {
                    lines.push(format!("💾 RAM: <code>{:.1} MB</code>", kb / 1024.0));
                }
            }
        }
    } else {
        lines.push("⚙️ Process: <b>không tìm thấy</b>".to_string());
    }

    // 3. Log file — tail 3 lines
    let log_path = config::get().data_dir.join("bot-api").join("bot-api.log");
    match tokio::fs::File::open(&log_path).await {
        Ok(mut f) => {
            if let Ok(meta) = f.metadata().await {
                let size = meta.len();
                let size_mb = size as f64 / 1024.0 / 1024.0;
                let read_len = size.min(4096) as usize;
                let offset = size.saturating_sub(read_len as u64);
                let _ = f.seek(std::io::SeekFrom::Start(offset)).await;
                let mut buf = vec![0u8; read_len];
                if f.read_exact(&mut buf).await.is_ok() {
                    let text = String::from_utf8_lossy(&buf);
                    let tail_lines: Vec<&str> = text.trim().lines().rev().take(3).collect();
                    let last_line = tail_lines.first().copied().unwrap_or("");
                    let lower = last_line.to_ascii_lowercase();
                    let has_error = lower.contains("error")
                        || lower.contains("crash")
                        || lower.contains("fatal")
                        || lower.contains("signal 6")
                        || lower.contains("no space");
                    lines.push(format!("📄 Log: <code>{size_mb:.2} MB</code> — dòng cuối:"));
                    let snippet: String = last_line.chars().take(200).collect();
                    lines.push(format!("<pre>{}</pre>", escape_html(&snippet)));
                    if has_error {
                        lines.push("⚠️ Phát hiện lỗi trong log!".to_string());
                    }
                } else {
                    lines.push("📄 Log: <i>không đọc được</i>".to_string());
                }
            } else {
                lines.push("📄 Log: <i>không đọc được</i>".to_string());
            }
        }
        Err(_) => {
            lines.push("📄 Log: <i>không đọc được</i>".to_string());
        }
    }

    // 4. Disk space
    if let Ok(out) = Command::new("df").args(["-h", "/"]).output().await {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if let Some(row) = stdout.trim().lines().nth(1) {
                let cols: Vec<&str> = row.split_whitespace().collect();
                if cols.len() >= 5 {
                    lines.push(format!(
                        "💿 Disk /: {} total, {} used, {} avail (<b>{}</b>)",
                        cols[1], cols[2], cols[3], cols[4]
                    ));
                }
            }
        }
    }

    lines.join("\n")
}

pub async fn cmd_status(ctx: &Ctx) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    let group_id = config::get().telegram.group_id;
    if msg.chat.id != group_id {
        return;
    }

    let (h, m, s) = uptime_hms();
    let uptime_str = format!("{h}g {m}p {s}s");
    let all = topics().all();
    let group_count = all.iter().filter(|e| e.r#type == 1).count();
    let dm_count = all.len() - group_count;

    let account_line = if let Some(api) = current_zalo_api() {
        match api.fetch_account_info().await {
            Ok(info) => {
                let name = info
                    .pointer("/profile/displayName")
                    .and_then(|v| v.as_str())
                    .or_else(|| info.pointer("/profile/zaloName").and_then(|v| v.as_str()))
                    .unwrap_or("?");
                format!("\n👤 Zalo: <b>{}</b> 🟢", escape_html(name))
            }
            Err(_) => "\n👤 Zalo: đã kết nối 🟢".to_string(),
        }
    } else {
        "\n👤 Zalo: <b>chưa kết nối</b>".to_string()
    };

    let local_api_section = if let Some(server_url) = config::get().telegram.local_server.as_deref()
    {
        let api_detail = get_local_api_status(server_url).await;
        format!(
            "\n\n🤖 <b>Local Bot API</b> (<code>{}</code>)\n{}",
            escape_html(server_url),
            api_detail
        )
    } else {
        "\n\n🌐 <b>Bot API</b>: official <code>api.telegram.org</code> (50 MB limit)".to_string()
    };

    let _ = tg()
        .send_message(
            group_id,
            &format!(
                "📊 <b>Trạng thái Bridge</b>{account_line}\n⏱ Uptime: <code>{uptime_str}</code>\n📌 Topics: <b>{}</b> ({group_count} nhóm, {dm_count} DM){local_api_section}",
                all.len()
            ),
            json!({ "parse_mode": "HTML" }),
        )
        .await;
}

pub async fn cmd_seed(ctx: &Ctx) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    if msg.chat.r#type != "private" {
        let _ = ctx
            .reply(
                "🔒 Hãy gửi <code>/seed</code> trong tin nhắn riêng với bot để tránh lộ khoá.",
                json!({ "parse_mode": "HTML" }),
            )
            .await;
        return;
    }
    if !require_telegram_operator(ctx, "xem khoá giải mã backup").await {
        return;
    }
    let mut opts = thread_reply_opts(msg.message_thread_id);
    opts["parse_mode"] = json!("HTML");

    let Some(sess) = load_app_session() else {
        let _ = ctx
            .reply(
                "❌ Chưa có session app. Dùng <code>/loginapp</code> trước.",
                opts,
            )
            .await;
        return;
    };
    let Some(dkey) = sess.dkey.filter(|s| !s.is_empty()) else {
        let _ = ctx
            .reply(
                "❌ Không tìm thấy <code>dkey</code> trong session. Đăng nhập lại bằng <code>/loginapp</code> để lấy.",
                opts,
            )
            .await;
        return;
    };
    let _ = ctx
        .reply(
            &format!(
                "🔑 <b>Backup decryption seed (dkey)</b>\n\n<code>{}</code>",
                escape_html(&dkey)
            ),
            opts,
        )
        .await;
}

pub async fn cmd_update(ctx: &Ctx) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    if msg.chat.id != config::get().telegram.group_id {
        return;
    }
    if !require_telegram_operator(ctx, "cập nhật bridge").await {
        return;
    }
    let found = trigger_update_check().await;
    if !found {
        let _ = ctx
            .reply(
                "✅ Bridge đã ở phiên bản mới nhất.",
                json!({ "parse_mode": "HTML" }),
            )
            .await;
    }
}

pub async fn cmd_admin(ctx: &Ctx, raw_args: &str) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    if msg.chat.id != config::get().telegram.group_id {
        return;
    }
    if !require_telegram_operator(ctx, "mở admin panel").await {
        return;
    }

    let sub = command_args(raw_args, ctx)
        .split_whitespace()
        .next()
        .unwrap_or("");
    if sub == "lookup" {
        let Some(reply) = msg.reply_to_message.as_ref() else {
            let _ = ctx
                .reply(
                    "ℹ️ Reply vào tin nhắn muốn tra mapping rồi gõ /admin lookup",
                    json!({}),
                )
                .await;
            return;
        };
        let sent = sent_msg_store().get(reply.message_id);
        let quote = msg_store().get_quote(reply.message_id);
        let mut lines = vec![
            format!("🔍 <b>Mapping tgMsgId={}</b>", reply.message_id),
            "━━━━━━━━━━━━━━━━".to_string(),
        ];
        if let Some(s) = sent {
            lines.push("📤 <b>sentMsgStore</b>".to_string());
            lines.push(format!(
                "   MsgIds: <code>[{}]</code>",
                s.msg_ids.join(", ")
            ));
            lines.push(format!(
                "   ZaloId: <code>{}</code>",
                escape_html(&s.zalo_id)
            ));
            lines.push(format!(
                "   Type:   <code>{}</code>",
                if s.thread_type == 1 { "Group" } else { "User" }
            ));
        } else {
            lines.push("📤 sentMsgStore: <i>không tìm thấy</i>".to_string());
        }
        if let Some(q) = quote {
            lines.push("💬 <b>msgStore quote</b>".to_string());
            lines.push(format!(
                "   MsgId:    <code>{}</code>",
                escape_html(&q.msg_id)
            ));
            lines.push(format!(
                "   CliMsgId: <code>{}</code>",
                escape_html(&q.cli_msg_id)
            ));
            lines.push(format!(
                "   UidFrom:  <code>{}</code>",
                escape_html(&q.uid_from)
            ));
        } else {
            lines.push("💬 msgStore quote: <i>không tìm thấy</i>".to_string());
        }
        let _ = ctx
            .reply(
                &lines.join("\n"),
                json!({
                    "parse_mode": "HTML",
                    "reply_markup": admin_back_markup(),
                }),
            )
            .await;
        return;
    }

    let _ = ctx
        .reply(
            "🛠 <b>ADMIN PANEL</b>\nChọn một mục bên dưới:",
            json!({
                "parse_mode": "HTML",
                "reply_markup": admin_menu_markup(),
            }),
        )
        .await;
}
