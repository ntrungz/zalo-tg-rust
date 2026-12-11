use super::commands::{admin_back_markup, admin_menu_markup};
use super::login::handle_login_cancel_callback;
use super::polls::do_lock_poll;
use super::search_admin::build_friend_requests_message;
use super::{
    build_topic_url, callback_message, current_zalo_api, has_restart_supervisor,
    is_telegram_group_admin, thread_reply_opts, uptime_hms, zalo_err_code,
};
use crate::config;
use crate::lifecycle;
use crate::store::{
    alias_cache, friends_cache, groups_cache, msg_store, poll_store, reaction_summary_store,
    sent_msg_store, topics, user_cache, TopicEntry,
};
use crate::telegram::api::tg;
use crate::telegram::bot::Ctx;
use crate::telegram::setup_wizard::handle_setup_callback;
use crate::telegram::types::ForumTopic;
use crate::updater::handle_update_callback;
use crate::util::format::escape_html;
use crate::zalo::zca::models::ReviewPendingMemberOptions;
use serde_json::json;
use std::time::Duration;

pub async fn dispatch_callback_query(ctx: &Ctx) {
    let Some(cb) = ctx.update.callback_query.as_ref() else {
        return;
    };
    let Some(data) = cb.data.as_deref() else {
        return;
    };

    if data.starts_with("setup:") {
        let Some(cb_msg) = callback_message(ctx) else {
            return;
        };
        let setup_chat_id = cb_msg.chat.id;
        let setup_thread_id = cb_msg.message_thread_id;
        handle_setup_callback(
            ctx,
            data,
            is_telegram_group_admin,
            move |text, opts| async move {
                let mut merged = opts;
                if let Some(tid) = setup_thread_id {
                    merged["message_thread_id"] = json!(tid);
                }
                let _ = tg().send_message(setup_chat_id, &text, merged).await;
            },
        )
        .await;
        return;
    }

    if data.starts_with("upd:") && handle_update_callback(ctx, data).await {
        return;
    }

    if let Some(rest) = data.strip_prefix("restart:") {
        let mut parts = rest.splitn(2, ':');
        let action = parts.next().unwrap_or("");
        let owner_id = parts.next().unwrap_or("");
        if cb.from.id.to_string() != owner_id || !is_telegram_group_admin(cb.from.id).await {
            let _ = ctx
                .answer_cb_query(Some("⛔ Bạn không có quyền thao tác."), true)
                .await;
            return;
        }
        if action == "cancel" {
            let _ = ctx.answer_cb_query(Some("Đã huỷ."), false).await;
            let _ = ctx
                .edit_message_text("❌ Đã huỷ khởi động lại.", json!({}))
                .await;
            return;
        }
        if action == "confirm" {
            if !has_restart_supervisor() {
                let _ = ctx
                    .answer_cb_query(Some("Không có process supervisor."), true)
                    .await;
                return;
            }
            let _ = ctx
                .answer_cb_query(Some("Đang khởi động lại…"), false)
                .await;
            let _ = ctx
                .edit_message_text("🔄 Bridge đang khởi động lại…", json!({}))
                .await;
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                lifecycle::request_shutdown("Restart requested from Telegram", 43).await;
            });
            return;
        }
    }

    if handle_login_cancel_callback(ctx, data).await {
        return;
    }

    if let Some(poll_id_str) = data.strip_prefix("lock_poll:") {
        let poll_id = poll_id_str.parse::<i64>().unwrap_or(0);
        let entry = poll_store().get_by_poll_id(poll_id);
        let api = current_zalo_api();
        match (entry, api) {
            (Some(entry), Some(api)) => {
                if let Err(err) = do_lock_poll(&entry, &api).await {
                    crate::log_error!("[TG→Zalo] lock_poll callback error: {err}");
                    let _ = ctx
                        .answer_cb_query(Some("❌ Lỗi khoá bình chọn"), false)
                        .await;
                } else {
                    let _ = ctx
                        .answer_cb_query(Some("✅ Đã khoá bình chọn"), false)
                        .await;
                }
            }
            _ => {
                let _ = ctx
                    .answer_cb_query(Some("❌ Không tìm thấy bình chọn."), false)
                    .await;
            }
        }
        return;
    }

    // ── lg: leave group confirm ──────────────────────────────────────────────
    if let Some(rest) = data.strip_prefix("lg:") {
        if rest == "cancel" {
            let _ = ctx.answer_cb_query(Some("❌ Đã huỷ"), false).await;
            let _ = ctx.edit_message_reply_markup(None).await;
            return;
        }
        let Ok(topic_id) = rest.parse::<i64>() else {
            let _ = ctx
                .answer_cb_query(Some("❌ Không tìm thấy topic"), false)
                .await;
            return;
        };
        let entry = topics().get_entry_by_topic(topic_id);
        let api = current_zalo_api();
        let (Some(entry), Some(api)) = (entry, api) else {
            let _ = ctx
                .answer_cb_query(Some("❌ Không tìm thấy topic"), false)
                .await;
            return;
        };
        match api.leave_group(&entry.zalo_id, None).await {
            Ok(_) => {
                topics().remove(topic_id);
                groups_cache().set(Vec::new());
                let _ = ctx.answer_cb_query(Some("✅ Đã rời nhóm"), false).await;
                let _ = ctx.edit_message_reply_markup(None).await;
                let group_id = config::get().telegram.group_id;
                let _ = tg().close_forum_topic(group_id, topic_id).await;
                let _ = tg()
                    .send_message(
                        group_id,
                        &format!(
                            "🚪 Đã rời nhóm <b>{}</b> và đóng topic.",
                            escape_html(&entry.name)
                        ),
                        json!({
                            "message_thread_id": topic_id,
                            "parse_mode": "HTML",
                        }),
                    )
                    .await;
            }
            Err(err) => {
                crate::log_error!("[cb/lg] {err}");
                let _ = ctx
                    .answer_cb_query(Some("❌ Rời nhóm thất bại"), false)
                    .await;
            }
        }
        return;
    }

    // ── fr: accept/reject incoming friend request from Zalo ──────────────────
    if let Some(rest) = data.strip_prefix("fr:") {
        let mut parts = rest.splitn(2, ':');
        let action = parts.next().unwrap_or("");
        let from_uid = parts.next().unwrap_or("");
        let Some(api) = current_zalo_api() else {
            let _ = ctx
                .answer_cb_query(Some("❌ Zalo chưa kết nối"), false)
                .await;
            return;
        };
        if from_uid.is_empty() {
            let _ = ctx
                .answer_cb_query(Some("❌ Zalo chưa kết nối"), false)
                .await;
            return;
        }
        let prev_text = callback_message(ctx)
            .and_then(|m| m.text.as_deref())
            .unwrap_or("");
        if action == "accept" {
            match api.accept_friend_request(from_uid).await {
                Ok(_) => {
                    let _ = ctx
                        .answer_cb_query(Some("✅ Đã chấp nhận kết bạn!"), false)
                        .await;
                    let _ = ctx.edit_message_reply_markup(None).await;
                    let _ = ctx
                        .edit_message_text(
                            &format!("{}\n\n✅ Đã chấp nhận", escape_html(prev_text)),
                            json!({ "parse_mode": "HTML" }),
                        )
                        .await;
                }
                Err(err) => {
                    crate::log_error!("[cb/fr] {err}");
                    let _ = ctx
                        .answer_cb_query(Some("❌ Thao tác thất bại"), false)
                        .await;
                }
            }
        } else {
            match api.reject_friend_request(from_uid).await {
                Ok(_) => {
                    let _ = ctx.answer_cb_query(Some("✅ Đã từ chối"), false).await;
                    let _ = ctx.edit_message_reply_markup(None).await;
                    let _ = ctx
                        .edit_message_text(
                            &format!("{}\n\n❌ Đã từ chối", escape_html(prev_text)),
                            json!({ "parse_mode": "HTML" }),
                        )
                        .await;
                }
                Err(err) => {
                    crate::log_error!("[cb/fr] {err}");
                    let _ = ctx
                        .answer_cb_query(Some("❌ Thao tác thất bại"), false)
                        .await;
                }
            }
        }
        return;
    }

    // ── af: send friend request ──────────────────────────────────────────────
    if let Some(user_id) = data.strip_prefix("af:") {
        let Some(api) = current_zalo_api() else {
            let _ = ctx
                .answer_cb_query(Some("❌ Zalo chưa kết nối"), false)
                .await;
            return;
        };
        match api
            .send_friend_request("Xin chào! Mình muốn kết bạn với bạn 😊", user_id)
            .await
        {
            Ok(_) => {
                let _ = ctx
                    .answer_cb_query(Some("✅ Đã gửi lời mời kết bạn!"), false)
                    .await;
                let _ = ctx.edit_message_reply_markup(None).await;
            }
            Err(err) => {
                crate::log_error!("[cb/af] {err}");
                let _ = ctx
                    .answer_cb_query(Some("❌ Gửi lời mời thất bại"), false)
                    .await;
            }
        }
        return;
    }

    // ── frq_pg: friend requests pagination ───────────────────────────────────
    if let Some(page_str) = data.strip_prefix("frq_pg:") {
        let page = page_str.parse::<usize>().unwrap_or(0);
        match build_friend_requests_message(page).await {
            Ok((text, reply_markup)) => {
                let mut opts = json!({ "parse_mode": "HTML" });
                if let Some(rm) = reply_markup {
                    opts["reply_markup"] = rm;
                }
                let _ = ctx.edit_message_text(&text, opts).await;
                let _ = ctx.answer_cb_query(None, false).await;
            }
            Err(err) => {
                crate::log_error!("[cb/frq_pg] {err}");
                let _ = ctx.answer_cb_query(Some("❌ Lỗi tải trang"), false).await;
            }
        }
        return;
    }

    // ── afr: accept friend request ───────────────────────────────────────────
    if let Some(user_id) = data.strip_prefix("afr:") {
        let Some(api) = current_zalo_api() else {
            let _ = ctx
                .answer_cb_query(Some("❌ Zalo chưa kết nối"), false)
                .await;
            return;
        };
        match api.accept_friend_request(user_id).await {
            Ok(_) => {
                let _ = ctx
                    .answer_cb_query(Some("✅ Đã chấp nhận lời mời kết bạn!"), false)
                    .await;
                let _ = ctx.edit_message_reply_markup(None).await;
            }
            Err(err) => {
                crate::log_error!("[cb/afr] {err}");
                let _ = ctx
                    .answer_cb_query(Some("❌ Không thể chấp nhận lời mời"), false)
                    .await;
            }
        }
        return;
    }

    // ── ufr: undo friend request ─────────────────────────────────────────────
    if let Some(user_id) = data.strip_prefix("ufr:") {
        let Some(api) = current_zalo_api() else {
            let _ = ctx
                .answer_cb_query(Some("❌ Zalo chưa kết nối"), false)
                .await;
            return;
        };
        match api.undo_friend_request(user_id).await {
            Ok(_) => {
                let _ = ctx
                    .answer_cb_query(Some("✅ Đã thu hồi lời mời kết bạn!"), false)
                    .await;
            }
            Err(err) => {
                crate::log_error!("[cb/ufr] {err}");
                let _ = ctx
                    .answer_cb_query(Some("❌ Không thể thu hồi lời mời"), false)
                    .await;
            }
        }
        return;
    }

    // ── gm: approve / reject group join request ──────────────────────────────
    if let Some(rest) = data.strip_prefix("gm:") {
        let mut parts = rest.splitn(3, ':');
        let action = parts.next().unwrap_or("");
        let group_id = parts.next().unwrap_or("");
        let uid = parts.next().unwrap_or("");
        let Some(api) = current_zalo_api() else {
            let _ = ctx
                .answer_cb_query(Some("❌ Zalo chưa kết nối"), false)
                .await;
            return;
        };
        if group_id.is_empty() || uid.is_empty() {
            let _ = ctx
                .answer_cb_query(Some("❌ Zalo chưa kết nối"), false)
                .await;
            return;
        }
        match api
            .review_pending_member_request(
                ReviewPendingMemberOptions {
                    members: vec![uid.to_string()],
                    is_approve: action == "approve",
                },
                group_id,
            )
            .await
        {
            Ok(_) => {
                let label = if action == "approve" {
                    "✅ Đã duyệt"
                } else {
                    "❌ Đã từ chối"
                };
                let _ = ctx.answer_cb_query(Some(label), false).await;
                let _ = ctx.edit_message_reply_markup(None).await;
                let prev_text = callback_message(ctx)
                    .and_then(|m| m.text.as_deref())
                    .unwrap_or("");
                let _ = ctx
                    .edit_message_text(
                        &format!("{}\n\n{label}", escape_html(prev_text)),
                        json!({ "parse_mode": "HTML" }),
                    )
                    .await;
            }
            Err(err) => {
                crate::log_error!("[cb/gm] {err}");
                let _ = ctx
                    .answer_cb_query(Some("❌ Thao tác thất bại"), false)
                    .await;
            }
        }
        return;
    }

    // ── jgi: join group from invite box ──────────────────────────────────────
    if let Some(group_id) = data.strip_prefix("jgi:") {
        let Some(api) = current_zalo_api() else {
            let _ = ctx
                .answer_cb_query(Some("❌ Zalo chưa kết nối"), false)
                .await;
            return;
        };
        match api.join_group_invite_box(group_id).await {
            Ok(_) => {
                let _ = ctx
                    .answer_cb_query(Some("✅ Đã tham gia nhóm!"), false)
                    .await;
                let _ = ctx.edit_message_reply_markup(None).await;
                groups_cache().set(Vec::new());
            }
            Err(err) => {
                crate::log_error!("[cb/jgi] {err}");
                if zalo_err_code(&err) == Some(240) {
                    let _ = ctx
                        .answer_cb_query(Some("⏳ Yêu cầu đã gửi — chờ admin duyệt"), false)
                        .await;
                } else {
                    let _ = ctx
                        .answer_cb_query(Some("❌ Không thể tham gia nhóm"), false)
                        .await;
                }
            }
        }
        return;
    }

    // ── admin: admin panel callbacks ─────────────────────────────────────────
    if let Some(action) = data.strip_prefix("admin:") {
        if !is_telegram_group_admin(cb.from.id).await {
            let _ = ctx
                .answer_cb_query(Some("⛔ Chỉ admin Telegram mới có thể thao tác."), true)
                .await;
            return;
        }
        match action {
            "close" => {
                let _ = ctx.delete_message().await;
            }
            "menu" => {
                let _ = ctx
                    .edit_message_text(
                        "🛠 <b>ADMIN PANEL</b>\nChọn một mục bên dưới:",
                        json!({
                            "parse_mode": "HTML",
                            "reply_markup": admin_menu_markup(),
                        }),
                    )
                    .await;
            }
            "status" => {
                let (h, m, s) = uptime_hms();
                let all = topics().all();
                let (_, size_bytes) = topics().stats();
                let h_bars = (h as usize).min(24);
                let uptime_bar = format!("{}{}", "█".repeat(h_bars), "░".repeat(24 - h_bars));
                let zalo_status = if let Some(api) = current_zalo_api() {
                    match api.fetch_account_info().await {
                        Ok(info) => {
                            let name = info
                                .pointer("/profile/displayName")
                                .and_then(|v| v.as_str())
                                .unwrap_or("?");
                            format!("🟢 {}", escape_html(name))
                        }
                        Err(_) => "🟢 Đã kết nối".to_string(),
                    }
                } else {
                    "🔴 Chưa kết nối".to_string()
                };
                let group_cnt = all.iter().filter(|e| e.r#type == 1).count();
                let dm_cnt = all.len() - group_cnt;
                let text = format!(
                    "📊 <b>TRẠNG THÁI</b>\n━━━━━━━━━━━━━━━━\n⏱ <b>Uptime</b>\n   {uptime_bar} <code>{h}g {m}p {s}s</code>\n👤 <b>Zalo</b>\n   {zalo_status}\n📌 <b>Topics</b>\n   Tổng: <b>{}</b> | Nhóm: <code>{group_cnt}</code> | DM: <code>{dm_cnt}</code>\n💾 <b>Topic file</b>\n   {:.1} KB",
                    all.len(),
                    size_bytes as f64 / 1024.0
                );
                let _ = ctx
                    .edit_message_text(
                        &text,
                        json!({
                            "parse_mode": "HTML",
                            "reply_markup": admin_back_markup(),
                        }),
                    )
                    .await;
            }
            "cache" => {
                let (m_cache, m_order, m_quotes) = msg_store().stats();
                let (uc_users, uc_groups) = user_cache().stats();
                let fc_count = friends_cache().stats();
                let gc_count = groups_cache().stats();
                let sm_entries = sent_msg_store().stats();
                let rs_entries = reaction_summary_store().stats();
                let m_pct = ((m_cache as f64 / 2000.0) * 100.0).round() as usize;
                let sm_pct = ((sm_entries as f64 / 5000.0) * 100.0).round() as usize;
                let uc_pct = ((uc_users as f64 / 5000.0) * 100.0).round() as usize;
                let bars = ((m_pct as f64 / 5.0).round() as usize).min(20);
                let m_bar = format!("{}{}", "█".repeat(bars), "░".repeat(20 - bars));
                let text = format!(
                    "🗄 <b>DUNG LƯỢNG CACHE</b>\n━━━━━━━━━━━━━━━━\n📨 <b>msgStore</b>\n   {m_bar} <code>{m_cache}/2000</code> ({m_pct}%)\n   Keys: <code>{m_cache}</code> | Order: <code>{m_order}</code> | Quotes: <code>{m_quotes}</code>\n📤 <b>sentMsgStore</b>\n   <code>{sm_entries}/5000</code> ({sm_pct}%)\n👥 <b>userCache</b>\n   <code>{uc_users}/5000</code> ({uc_pct}%) | Groups: <code>{uc_groups}</code>\n👫 <b>friendsCache</b>: <code>{fc_count}</code>\n🏘 <b>groupsCache</b>: <code>{gc_count}</code>\n❤️ <b>reactionSummaries</b>: <code>{rs_entries}</code>"
                );
                let _ = ctx
                    .edit_message_text(
                        &text,
                        json!({
                            "parse_mode": "HTML",
                            "reply_markup": admin_back_markup(),
                        }),
                    )
                    .await;
            }
            "lookup" => {
                let _ = ctx
                    .edit_message_text(
                        "🔍 <b>TRA MAPPING</b>\n━━━━━━━━━━━━━━━━\nReply vào tin nhắn cần tra rồi gõ:\n<code>/admin lookup</code>",
                        json!({
                            "parse_mode": "HTML",
                            "reply_markup": admin_back_markup(),
                        }),
                    )
                    .await;
            }
            _ => {}
        }
        return;
    }

    // ── sc: / sg: open or create topic from search/addgroup ──────────────────
    let (is_group, entity_id) = if let Some(id) = data.strip_prefix("sg:") {
        (true, id)
    } else if let Some(id) = data.strip_prefix("sc:") {
        (false, id)
    } else {
        return;
    };

    if entity_id.is_empty() {
        let _ = ctx
            .answer_cb_query(Some("❌ Dữ liệu không hợp lệ"), false)
            .await;
        return;
    }

    let thread_type: u8 = if is_group { 1 } else { 0 };
    let group_id = config::get().telegram.group_id;

    if let Some(existing) = topics().get_topic_by_zalo(entity_id, thread_type) {
        let mut opts = thread_reply_opts(Some(existing));
        opts["reply_markup"] = json!({
            "inline_keyboard": [[{ "text": "Mở topic ↗", "url": build_topic_url(existing) }]]
        });
        let topic_alive = match tg()
            .send_message(group_id, "💬 Topic đang hoạt động. Nhấn để xem.", opts)
            .await
        {
            Ok(_) => true,
            Err(check_err) => {
                let msg_lower = check_err.to_string().to_ascii_lowercase();
                if msg_lower.contains("thread not found")
                    || msg_lower.contains("message thread not found")
                    || msg_lower.contains("topic_closed")
                    || msg_lower.contains("the message thread is closed")
                {
                    crate::log_warn!(
                        "[sc/sg] Topic {existing} is gone — removing stale mapping for {entity_id}"
                    );
                    topics().remove(existing);
                    false
                } else {
                    true
                }
            }
        };
        if topic_alive {
            let _ = ctx
                .answer_cb_query(Some("ℹ️ Topic đã tồn tại"), false)
                .await;
            return;
        }
    }

    let api = current_zalo_api();
    let display_name = if !is_group {
        let mut name = alias_cache().get(entity_id);
        if name.is_none() {
            name = friends_cache().get(entity_id).map(|f| f.display_name);
        }
        if name.is_none() {
            if let Some(ref a) = api {
                if let Ok(resp) = a.get_user_info(&[entity_id.to_string()]).await {
                    name = resp
                        .pointer(&format!("/changed_profiles/{entity_id}/displayName"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                }
            }
        }
        name.filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Zalo {entity_id}"))
    } else {
        let mut name = groups_cache()
            .search("", usize::MAX)
            .into_iter()
            .find(|g| g.group_id == entity_id)
            .map(|g| g.name);
        if name.is_none() {
            if let Some(ref a) = api {
                if let Ok(info) = a.get_group_info(&[entity_id.to_string()]).await {
                    name = info
                        .pointer(&format!("/gridInfoMap/{entity_id}/name"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                }
            }
        }
        name.filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Nhóm {entity_id}"))
    };

    let icon_color: i64 = if is_group { 0x6FB9F0 } else { 0xFF93B2 };
    let prefix = if is_group { "👥" } else { "👤" };
    let topic_title: String = format!("{prefix} {display_name}")
        .chars()
        .take(128)
        .collect();

    match tg()
        .call::<ForumTopic>(
            "createForumTopic",
            json!({
                "chat_id": group_id,
                "name": topic_title,
                "icon_color": icon_color,
            }),
        )
        .await
    {
        Ok(topic) => {
            let topic_id = topic.message_thread_id;
            topics().set(TopicEntry {
                topic_id,
                zalo_id: entity_id.to_string(),
                r#type: thread_type,
                name: display_name.clone(),
            });
            crate::log_info!(
                "[search/cb] Created {} topic \"{}\" (topicId={})",
                if is_group { "group" } else { "DM" },
                display_name,
                topic_id
            );
            let _ = ctx.answer_cb_query(Some("✅ Đã tạo topic!"), false).await;
            let body = if is_group {
                format!(
                    "✅ Đã tạo topic cho nhóm <b>{}</b>.\nTin nhắn từ nhóm sẽ xuất hiện tại đây.",
                    escape_html(&display_name)
                )
            } else {
                format!(
                    "✅ Đã tạo topic cho <b>{}</b>.\nNhắn tin tại đây để chat với họ qua Zalo.",
                    escape_html(&display_name)
                )
            };
            let _ = tg()
                .send_message(
                    group_id,
                    &body,
                    json!({ "message_thread_id": topic_id, "parse_mode": "HTML" }),
                )
                .await;
        }
        Err(err) => {
            crate::log_error!("[search/cb] createForumTopic failed: {err}");
            let _ = ctx
                .answer_cb_query(Some("❌ Tạo topic thất bại"), false)
                .await;
        }
    }
}
