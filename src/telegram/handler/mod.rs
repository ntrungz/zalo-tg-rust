mod callbacks;
mod commands;
mod login;
mod media_fwd;
mod messages;
mod polls;
mod reactions;
mod search_admin;
mod text;

use crate::config;
use crate::store::{msg_store, sent_msg_store, SentMsgInfo, ZaloQuoteData};
use crate::telegram::api::tg;
use crate::telegram::bot::Ctx;
use crate::telegram::types::Message;
use crate::zalo::client::{current as zalo_current, set_current as zalo_set_current};
use crate::zalo::zca::models::ZaloApiError;
use crate::zalo::zca::ZaloApi;
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::{LazyLock, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type OnZaloLoginFn = Box<dyn Fn(Arc<ZaloApi>) -> BoxFuture + Send + Sync>;

use std::sync::Arc;

static BRIDGE_START_TIME: LazyLock<Instant> = LazyLock::new(Instant::now);
static ON_ZALO_LOGIN: LazyLock<Mutex<Option<Arc<OnZaloLoginFn>>>> =
    LazyLock::new(|| Mutex::new(None));

pub fn setup_telegram_handler<F, Fut>(on_zalo_login: F)
where
    F: Fn(Arc<ZaloApi>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let _ = *BRIDGE_START_TIME;
    let wrapped: Arc<OnZaloLoginFn> = Arc::new(Box::new(move |api| Box::pin(on_zalo_login(api))));
    let mut guard = ON_ZALO_LOGIN.lock().unwrap();
    *guard = Some(wrapped);
}

pub async fn dispatch_command(name: &str, args: &str, ctx: &Ctx) -> bool {
    let cmd = name
        .trim()
        .trim_start_matches('/')
        .split('@')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    match cmd.as_str() {
        "login" => login::cmd_login(ctx, false).await,
        "loginweb" => login::cmd_login(ctx, true).await,
        "loginapp" => login::cmd_loginapp(ctx).await,
        "restart" => commands::cmd_restart(ctx).await,
        "setup" => commands::cmd_setup(ctx).await,
        "topic" => commands::cmd_topic(ctx, args).await,
        "group_info" => commands::cmd_group_info(ctx, args, false).await,
        "group_infoall" => commands::cmd_group_info(ctx, args, true).await,
        "history" => commands::cmd_history(ctx, args).await,
        "autoreply" => commands::cmd_autoreply(ctx, args).await,
        "recall" => commands::cmd_recall(ctx).await,
        "search" => search_admin::cmd_search(ctx, args).await,
        "addgroup" => search_admin::cmd_addgroup(ctx).await,
        "addfriend" => search_admin::cmd_addfriend(ctx, args).await,
        "friendrequests" => search_admin::cmd_friendrequests(ctx).await,
        "joingroup" => search_admin::cmd_joingroup(ctx, args).await,
        "leavegroup" => search_admin::cmd_leavegroup(ctx).await,
        "status" => commands::cmd_status(ctx).await,
        "seed" => commands::cmd_seed(ctx).await,
        "update" => commands::cmd_update(ctx).await,
        "admin" => commands::cmd_admin(ctx, args).await,
        _ => return false,
    }
    true
}

pub async fn dispatch_callback_query(ctx: &Ctx) {
    callbacks::dispatch_callback_query(ctx).await;
}

pub async fn dispatch_message_reaction(ctx: &Ctx) {
    reactions::dispatch_message_reaction(ctx).await;
}

pub async fn dispatch_message(ctx: &Ctx) {
    messages::dispatch_message(ctx).await;
}

pub async fn dispatch_poll(ctx: &Ctx) {
    polls::dispatch_poll(ctx).await;
}

pub async fn dispatch_poll_answer(ctx: &Ctx) {
    polls::dispatch_poll_answer(ctx).await;
}

// ── Shared helpers for submodules ────────────────────────────────────────────

pub(super) struct SendingGuard {
    zalo_id: String,
}

impl SendingGuard {
    pub fn new(zalo_id: impl Into<String>) -> Self {
        let zalo_id = zalo_id.into();
        sent_msg_store().mark_sending(&zalo_id);
        Self { zalo_id }
    }
}

impl Drop for SendingGuard {
    fn drop(&mut self) {
        sent_msg_store().unmark_sending(&self.zalo_id);
    }
}

pub(super) fn current_zalo_api() -> Option<Arc<ZaloApi>> {
    zalo_current()
}

pub(super) fn set_current_zalo_api(api: Arc<ZaloApi>) {
    zalo_set_current(Some(api));
}

pub(super) async fn invoke_on_zalo_login(api: Arc<ZaloApi>) {
    let cb = {
        let guard = ON_ZALO_LOGIN.lock().unwrap();
        guard.clone()
    };
    if let Some(f) = cb {
        f(api).await;
    }
}

pub(super) fn callback_message(ctx: &Ctx) -> Option<&Message> {
    ctx.update
        .callback_query
        .as_ref()
        .and_then(|cb| cb.message.as_ref())
}

pub(super) async fn is_telegram_group_admin(user_id: i64) -> bool {
    let group_id = config::get().telegram.group_id;
    match tg().get_chat_member(group_id, user_id).await {
        Ok(member) => matches!(member.status.as_str(), "creator" | "administrator"),
        Err(_) => false,
    }
}

pub(super) async fn require_telegram_operator(ctx: &Ctx, action: &str) -> bool {
    if let Some(from) = ctx.from() {
        if is_telegram_group_admin(from.id).await {
            return true;
        }
    }
    let _ = ctx
        .reply(
            &format!("⛔ Chỉ admin Telegram mới có thể {action}."),
            json!({}),
        )
        .await;
    false
}

pub(super) fn has_restart_supervisor() -> bool {
    std::env::var("ZALO_TG_RUNNER")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

pub(super) fn build_topic_url(topic_id: i64) -> String {
    let chat_id = config::get().telegram.group_id.to_string();
    let internal = if let Some(rest) = chat_id.strip_prefix("-100") {
        rest
    } else {
        chat_id.strip_prefix('-').unwrap_or(&chat_id)
    };
    format!("https://t.me/c/{internal}/{topic_id}")
}

pub(super) fn uptime_hms() -> (u64, u64, u64) {
    let secs = BRIDGE_START_TIME.elapsed().as_secs();
    (secs / 3600, (secs % 3600) / 60, secs % 60)
}

pub(super) fn thread_reply_opts(thread_id: Option<i64>) -> Value {
    match thread_id {
        Some(tid) => json!({ "message_thread_id": tid }),
        None => json!({}),
    }
}

pub(super) fn command_args<'a>(args: &'a str, ctx: &'a Ctx) -> &'a str {
    let trimmed = args.trim();
    if !trimmed.is_empty() {
        return trimmed;
    }
    if let Some(text) = ctx.update.message.as_ref().and_then(|m| m.text.as_deref()) {
        if text.starts_with('/') {
            if let Some(idx) = text.find(char::is_whitespace) {
                return text[idx..].trim();
            }
        }
    }
    ""
}

pub(super) fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub(super) fn now_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(super) fn val_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub(super) fn extract_send_msg_id(val: &Value) -> Option<String> {
    val.pointer("/message/msgId")
        .and_then(val_to_string)
        .or_else(|| val.pointer("/attachment/0/msgId").and_then(val_to_string))
        .or_else(|| val.get("msgId").and_then(val_to_string))
}

pub(super) fn extract_all_send_msg_ids(val: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(id) = val.pointer("/message/msgId").and_then(val_to_string) {
        ids.push(id);
    }
    if let Some(arr) = val.get("attachment").and_then(|v| v.as_array()) {
        for a in arr {
            if let Some(id) = a.get("msgId").and_then(val_to_string) {
                ids.push(id);
            }
        }
    }
    ids
}

pub(super) fn zalo_err_code(err: &anyhow::Error) -> Option<i64> {
    err.downcast_ref::<ZaloApiError>().and_then(|e| e.code)
}

pub(super) fn save_sent_and_quote(
    tg_msg_id: i64,
    zalo_msg_id: &str,
    own_uid: &str,
    zalo_id: &str,
    thread_type_u8: u8,
    content: &str,
) {
    sent_msg_store().save(
        tg_msg_id,
        SentMsgInfo {
            msg_ids: vec![zalo_msg_id.to_string()],
            zalo_id: zalo_id.to_string(),
            thread_type: thread_type_u8,
        },
    );
    msg_store().save(
        tg_msg_id,
        &[zalo_msg_id.to_string()],
        ZaloQuoteData {
            msg_id: zalo_msg_id.to_string(),
            cli_msg_id: String::new(),
            uid_from: own_uid.to_string(),
            ts: now_sec().to_string(),
            msg_type: "webchat".to_string(),
            content: Value::String(content.to_string()),
            ttl: 0,
            zalo_id: zalo_id.to_string(),
            thread_type: thread_type_u8,
        },
    );
}
