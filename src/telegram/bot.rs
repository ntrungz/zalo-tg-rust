use crate::telegram::api::{tg, TgError};
use crate::telegram::types::*;
use crate::util::utf16;
use anyhow::{bail, Result};
use futures_util::future::join_all;
use serde_json::{json, Value};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct Ctx {
    pub update: Update,
    pub bot_username: Option<String>,
}

impl std::ops::Deref for Ctx {
    type Target = Update;

    fn deref(&self) -> &Self::Target {
        &self.update
    }
}

impl Ctx {
    pub fn chat_id(&self) -> Option<i64> {
        if let Some(msg) = &self.update.message {
            return Some(msg.chat.id);
        }
        if let Some(cq) = &self.update.callback_query {
            if let Some(msg) = &cq.message {
                return Some(msg.chat.id);
            }
        }
        if let Some(mr) = &self.update.message_reaction {
            return Some(mr.chat.id);
        }
        None
    }

    pub fn thread_id(&self) -> Option<i64> {
        if let Some(msg) = &self.update.message {
            return msg.message_thread_id;
        }
        if let Some(cq) = &self.update.callback_query {
            if let Some(msg) = &cq.message {
                return msg.message_thread_id;
            }
        }
        None
    }

    pub fn message_id(&self) -> Option<i64> {
        if let Some(msg) = &self.update.message {
            return Some(msg.message_id);
        }
        if let Some(cq) = &self.update.callback_query {
            if let Some(msg) = &cq.message {
                return Some(msg.message_id);
            }
        }
        if let Some(mr) = &self.update.message_reaction {
            return Some(mr.message_id);
        }
        None
    }

    pub fn from(&self) -> Option<&User> {
        if let Some(msg) = &self.update.message {
            return msg.from.as_ref();
        }
        if let Some(cq) = &self.update.callback_query {
            return Some(&cq.from);
        }
        if let Some(mr) = &self.update.message_reaction {
            return mr.user.as_ref();
        }
        if let Some(pa) = &self.update.poll_answer {
            return pa.user.as_ref();
        }
        None
    }

    pub async fn reply(&self, text: &str, mut extra: Value) -> Result<Message> {
        let chat_id = self
            .chat_id()
            .ok_or_else(|| anyhow::anyhow!("Cannot reply: missing chat_id in update"))?;
        if extra.is_null() {
            extra = json!({});
        }
        if let Some(obj) = extra.as_object_mut() {
            if !obj.contains_key("message_thread_id") {
                if let Some(tid) = self.thread_id() {
                    obj.insert("message_thread_id".to_string(), json!(tid));
                }
            }
        }
        tg().send_message(chat_id, text, extra).await
    }

    pub async fn answer_cb_query(&self, text: Option<&str>, show_alert: bool) -> Result<bool> {
        let cq = self
            .update
            .callback_query
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Not a callback_query update"))?;
        tg().answer_callback_query(&cq.id, text, show_alert).await
    }

    pub async fn edit_message_text(&self, text: &str, extra: Value) -> Result<Value> {
        let chat_id = self
            .chat_id()
            .ok_or_else(|| anyhow::anyhow!("Cannot edit message: missing chat_id"))?;
        let message_id = self
            .message_id()
            .ok_or_else(|| anyhow::anyhow!("Cannot edit message: missing message_id"))?;
        tg().edit_message_text(chat_id, message_id, text, extra)
            .await
    }

    pub async fn edit_message_reply_markup(&self, reply_markup: Option<Value>) -> Result<Value> {
        let chat_id = self
            .chat_id()
            .ok_or_else(|| anyhow::anyhow!("Cannot edit markup: missing chat_id"))?;
        let message_id = self
            .message_id()
            .ok_or_else(|| anyhow::anyhow!("Cannot edit markup: missing message_id"))?;
        tg().edit_message_reply_markup(chat_id, message_id, reply_markup)
            .await
    }

    pub async fn delete_message(&self) -> Result<bool> {
        let chat_id = self
            .chat_id()
            .ok_or_else(|| anyhow::anyhow!("Cannot delete message: missing chat_id"))?;
        let message_id = self
            .message_id()
            .ok_or_else(|| anyhow::anyhow!("Cannot delete message: missing message_id"))?;
        tg().delete_message(chat_id, message_id).await
    }
}

pub fn bot_commands() -> Vec<BotCommand> {
    let cmds = [
        ("login", "Đăng nhập Zalo bằng QR (Web API)"),
        ("loginweb", "Đăng nhập Zalo bằng QR (Web API, giống /login)"),
        ("loginapp", "Đăng nhập Zalo bằng QR (PC App API)"),
        ("search", "Tìm tên, nhóm hoặc số điện thoại"),
        (
            "group_info",
            "Xem thông tin & thành viên nhóm Zalo hiện tại",
        ),
        ("group_infoall", "Xem toàn bộ thành viên nhóm Zalo hiện tại"),
        ("recall", "Thu hồi tin nhắn đã gửi sang Zalo"),
        ("topic", "Quản lý topic: list | info | delete"),
        ("history", "Nạp lịch sử chat nhóm vào topic hiện tại"),
        ("autoreply", "Tự trả lời DM khi offline: on | off | status"),
        ("addgroup", "Tạo nhóm Zalo mới từ topic hiện tại"),
        ("addfriend", "Gửi lời mời kết bạn Zalo"),
        ("friendrequests", "Xem & duyệt lời mời kết bạn đang chờ"),
        ("joingroup", "Tham gia nhóm Zalo qua link mời"),
        ("leavegroup", "Rời nhóm Zalo của topic hiện tại"),
        ("status", "Xem trạng thái kết nối & thống kê bridge"),
        ("restart", "Khởi động lại bridge (chỉ admin)"),
        ("setup", "Cấu hình biến env qua wizard (chỉ admin)"),
        ("admin", "Admin panel: trạng thái, cache, tra mapping"),
        ("update", "Kiểm tra bản cập nhật mới cho bridge"),
        ("seed", "Xem mã seed giải mã backup Zalo"),
    ];
    cmds.into_iter()
        .map(|(command, description)| BotCommand {
            command: command.to_string(),
            description: description.to_string(),
        })
        .collect()
}

pub async fn sync_telegram_commands() -> Result<()> {
    let cmds = bot_commands();
    let ok = tg().set_my_commands(&cmds).await?;
    if !ok {
        bail!("setMyCommands returned false");
    }
    Ok(())
}

pub fn parse_bot_command(msg: &Message, bot_username: Option<&str>) -> Option<(String, String)> {
    let text = msg.text.as_deref()?;
    let first = msg.entities.first()?;
    if first.r#type != "bot_command" || first.offset != 0 || first.length <= 1 {
        return None;
    }
    let token = utf16::slice16(text, 0, first.length);
    let raw_cmd = token.strip_prefix('/')?;
    let cmd_name = match raw_cmd.split_once('@') {
        Some((cmd, target_bot)) => {
            if let Some(expected) = bot_username {
                if !target_bot.eq_ignore_ascii_case(expected) {
                    return None;
                }
            }
            cmd
        }
        None => raw_cmd,
    };
    if cmd_name.is_empty() {
        return None;
    }
    let args = utf16::slice16_from(text, first.length).trim().to_string();
    Some((cmd_name.to_string(), args))
}

async fn dispatch_update(ctx: Ctx) {
    if let Some(cq) = &ctx.update.callback_query {
        let data = cq.data.as_deref().unwrap_or("");
        if crate::updater::handle_update_callback(&ctx, data).await {
            return;
        }
        crate::telegram::handler::dispatch_callback_query(&ctx).await;
        return;
    }

    if let Some(msg) = &ctx.update.message {
        if let Some((cmd, args)) = parse_bot_command(msg, ctx.bot_username.as_deref()) {
            if crate::telegram::handler::dispatch_command(&cmd, &args, &ctx).await {
                return;
            }
        }
        crate::telegram::handler::dispatch_message(&ctx).await;
        return;
    }

    if ctx.update.message_reaction.is_some() {
        crate::telegram::handler::dispatch_message_reaction(&ctx).await;
        return;
    }

    if ctx.update.poll.is_some() {
        crate::telegram::handler::dispatch_poll(&ctx).await;
        return;
    }

    if ctx.update.poll_answer.is_some() {
        crate::telegram::handler::dispatch_poll_answer(&ctx).await;
    }
}

static POLL_CANCEL: LazyLock<Mutex<Option<CancellationToken>>> = LazyLock::new(|| Mutex::new(None));

fn is_fatal_polling_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(tg_err) = cause.downcast_ref::<TgError>() {
            if matches!(tg_err.code, Some(401) | Some(409)) {
                return true;
            }
        }
    }
    false
}

pub async fn start_polling<F, Fut>(on_ready: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let cancel = CancellationToken::new();
    {
        let mut g = POLL_CANCEL.lock().unwrap();
        if let Some(old) = g.take() {
            old.cancel();
        }
        *g = Some(cancel.clone());
    }

    let mut bot_username = None;
    let mut on_ready = Some(on_ready);
    let mut offset: i64 = 0;
    let mut backoff_secs: u64 = 1;
    const ALLOWED_UPDATES: &[&str] = &[
        "message",
        "callback_query",
        "message_reaction",
        "poll_answer",
        "poll",
    ];

    // Fetch bot username & announce readiness
    while !cancel.is_cancelled() {
        match tokio::select! {
            _ = cancel.cancelled() => break,
            res = tg().get_me() => res,
        } {
            Ok(me) => {
                bot_username = me.username;
                if let Some(cb) = on_ready.take() {
                    cb().await;
                }
                break;
            }
            Err(err) => {
                if is_fatal_polling_error(&err) {
                    crate::log_error!("[Telegram] Fatal auth/conflict error in getMe: {err}");
                    crate::lifecycle::request_shutdown("Telegram polling failure", 43).await;
                    return;
                }
                crate::log_warn!("[Telegram] getMe failed, retrying in {backoff_secs}s: {err}");
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(30);
            }
        }
    }

    backoff_secs = 1;

    while !cancel.is_cancelled() {
        let updates_res = tokio::select! {
            _ = cancel.cancelled() => break,
            res = tg().get_updates(offset, 30, ALLOWED_UPDATES) => res,
        };

        match updates_res {
            Ok(updates) => {
                backoff_secs = 1;
                if updates.is_empty() {
                    continue;
                }
                if let Some(max_id) = updates.iter().map(|u| u.update_id).max() {
                    offset = max_id + 1;
                }

                let mut handles = Vec::with_capacity(updates.len());
                for update in updates {
                    let uid = update.update_id;
                    let ctx = Ctx {
                        update,
                        bot_username: bot_username.clone(),
                    };
                    handles.push((uid, tokio::spawn(dispatch_update(ctx))));
                }
                let joined = join_all(handles.into_iter().map(|(uid, h)| async move {
                    if let Err(err) = h.await {
                        crate::log_error!("[Telegram] Update {uid} failed/panicked: {err}");
                    }
                }));
                joined.await;
            }
            Err(err) => {
                if is_fatal_polling_error(&err) {
                    crate::log_error!("[Telegram] Fatal polling error: {err}");
                    crate::lifecycle::request_shutdown("Telegram polling failure", 43).await;
                    break;
                }
                crate::log_warn!("[Telegram] getUpdates error, retrying in {backoff_secs}s: {err}");
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(30);
            }
        }
    }
}

pub async fn stop_polling() {
    let token = POLL_CANCEL.lock().unwrap().take();
    if let Some(t) = token {
        t.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bot_commands_has_all_21_commands_including_seed() {
        let cmds = bot_commands();
        assert_eq!(cmds.len(), 21);
        assert!(cmds.iter().any(|c| c.command == "seed"));
        assert!(cmds.iter().any(|c| c.command == "login"));
        assert!(cmds.iter().any(|c| c.command == "update"));
    }

    #[test]
    fn parse_bot_command_handles_plain_and_targeted_and_utf16() {
        let msg = Message {
            message_id: 1,
            text: Some("/search@my_bot Nguyễn Văn A".to_string()),
            entities: vec![MessageEntity {
                r#type: "bot_command".to_string(),
                offset: 0,
                length: 14,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            parse_bot_command(&msg, Some("my_bot")),
            Some(("search".to_string(), "Nguyễn Văn A".to_string()))
        );
        assert_eq!(parse_bot_command(&msg, Some("other_bot")), None);

        let plain = Message {
            message_id: 2,
            text: Some("/status".to_string()),
            entities: vec![MessageEntity {
                r#type: "bot_command".to_string(),
                offset: 0,
                length: 7,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            parse_bot_command(&plain, Some("my_bot")),
            Some(("status".to_string(), String::new()))
        );
    }

    #[test]
    fn ctx_helpers_extract_fields_from_message_and_callback() {
        let ctx = Ctx {
            update: Update {
                update_id: 10,
                callback_query: Some(CallbackQuery {
                    id: "cb1".into(),
                    from: User {
                        id: 42,
                        first_name: "Alice".into(),
                        ..Default::default()
                    },
                    message: Some(Message {
                        message_id: 99,
                        message_thread_id: Some(77),
                        chat: Chat {
                            id: -1001,
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                    data: Some("action:1".into()),
                }),
                ..Default::default()
            },
            bot_username: Some("zalo_bot".into()),
        };
        assert_eq!(ctx.chat_id(), Some(-1001));
        assert_eq!(ctx.thread_id(), Some(77));
        assert_eq!(ctx.message_id(), Some(99));
        assert_eq!(ctx.from().map(|u| u.id), Some(42));
    }
}
