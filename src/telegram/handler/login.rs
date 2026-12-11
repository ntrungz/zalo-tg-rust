use super::{
    current_zalo_api, invoke_on_zalo_login, now_ms, require_telegram_operator,
    set_current_zalo_api, thread_reply_opts,
};
use crate::config;
use crate::telegram::api::{tg, InputFile, TgError};
use crate::telegram::bot::Ctx;
use crate::util::format::escape_html;
use crate::util::tg_queue::tg_queue;
use crate::zalo::app_api::invalidate_app_session;
use crate::zalo::client::{cancel_active_qr_login, trigger_qr_login, QRLoginHooks};
use crate::zalo::handler::reset_member_cache_loaded;
use crate::zalo::login_app::{cancel_active_app_login, trigger_app_login, AppLoginHooks};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginKind {
    Web,
    App,
}

impl LoginKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::App => "app",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "web" => Some(Self::Web),
            "app" => Some(Self::App),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct ActiveLoginSession {
    id: String,
    cancelled: bool,
    requested_by: i64,
}

static QR_LOGIN_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static APP_LOGIN_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static ACTIVE_WEB_SESSION: LazyLock<Mutex<Option<ActiveLoginSession>>> =
    LazyLock::new(|| Mutex::new(None));
static ACTIVE_APP_SESSION: LazyLock<Mutex<Option<ActiveLoginSession>>> =
    LazyLock::new(|| Mutex::new(None));

fn new_login_session(requested_by: i64) -> ActiveLoginSession {
    let rand_part: u32 = rand::random();
    ActiveLoginSession {
        id: format!("{:x}{:05x}", now_ms(), rand_part & 0xFFFFF),
        cancelled: false,
        requested_by,
    }
}

fn is_local_file_400_error(err: &anyhow::Error) -> bool {
    let Some(tg_err) = err.downcast_ref::<TgError>() else {
        return false;
    };
    if tg_err.code != Some(400) {
        return false;
    }
    let d = tg_err.description.to_ascii_lowercase();
    d.contains("file://")
        || d.contains("http url")
        || d.contains("url host")
        || d.contains("wrong file")
        || (d.contains("failed to get") && d.contains("url"))
        || (d.contains("file") && d.contains("not found"))
        || d.contains("can't open")
        || (d.contains("unsupported") && d.contains("protocol"))
}

async fn send_qr_photo(
    chat_id: i64,
    thread_id: Option<i64>,
    image_path: PathBuf,
    kind: LoginKind,
    session_id: &str,
) -> anyhow::Result<()> {
    let mut options = json!({
        "caption": "📱 Mở ứng dụng <b>Zalo</b> → Cài đặt → Quét mã QR để đăng nhập.",
        "parse_mode": "HTML",
        "reply_markup": {
            "inline_keyboard": [[{
                "text": "🛑 Dừng phiên đăng nhập",
                "callback_data": format!("login_cancel:{}:{}", kind.as_str(), session_id),
            }]]
        }
    });
    if let Some(tid) = thread_id {
        options["message_thread_id"] = json!(tid);
    }

    if config::get().telegram.local_server.is_some() {
        let uri = format!("file://{}", image_path.display());
        let opts_clone = options.clone();
        match tg_queue(|| {
            let uri = uri.clone();
            let opts = opts_clone.clone();
            async move {
                tg().send_photo(chat_id, InputFile::LocalUri(uri), opts)
                    .await
            }
        })
        .await
        {
            Ok(_) => return Ok(()),
            Err(err) => {
                if !is_local_file_400_error(&err) {
                    return Err(err);
                }
                crate::log_warn!(
                    "[Telegram] QR delivery: local URI rejected ({err}); retrying multipart"
                );
            }
        }
    }

    let image = tokio::fs::read(&image_path).await?;
    tg_queue(|| {
        let bytes = image.clone();
        let opts = options.clone();
        async move {
            tg().send_photo(
                chat_id,
                InputFile::Bytes {
                    name: "zalo-qr.png".to_string(),
                    data: bytes,
                },
                opts,
            )
            .await
        }
    })
    .await?;
    Ok(())
}

fn is_session_cancelled(kind: LoginKind, session_id: &str) -> bool {
    let slot = match kind {
        LoginKind::Web => &ACTIVE_WEB_SESSION,
        LoginKind::App => &ACTIVE_APP_SESSION,
    };
    let guard = slot.lock().unwrap();
    guard
        .as_ref()
        .map(|s| s.id == session_id && s.cancelled)
        .unwrap_or(false)
}

async fn run_web_login_flow(
    chat_id: i64,
    thread_id: Option<i64>,
    requested_by: i64,
    reset_member_cache: bool,
) {
    if QR_LOGIN_IN_PROGRESS
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        let _ = tg()
            .send_message(
                chat_id,
                "⏳ Đang có phiên đăng nhập khác đang chạy. Vui lòng chờ...",
                thread_reply_opts(thread_id),
            )
            .await;
        return;
    }

    let session = new_login_session(requested_by);
    let session_id = session.id.clone();
    {
        let mut guard = ACTIVE_WEB_SESSION.lock().unwrap();
        *guard = Some(session);
    }

    let msg_opts = thread_reply_opts(thread_id);
    let _ = tg()
        .send_message(chat_id, "🔄 Đang tạo mã QR Zalo...", msg_opts.clone())
        .await;

    let sid_qr = session_id.clone();
    let sid_exp = session_id.clone();
    let sid_scan = session_id.clone();
    let sid_dec = session_id.clone();
    let sid_ok = session_id.clone();
    let _ = (&sid_exp, &sid_scan, &sid_dec, &sid_ok);

    let hooks = QRLoginHooks {
        on_qr_ready: Some(Box::new(move |image_path, _code| {
            let sid = sid_qr.clone();
            Box::pin(async move {
                send_qr_photo(chat_id, thread_id, image_path, LoginKind::Web, &sid).await
            })
        })),
        on_expired: Some(Box::new(move || {
            Box::pin(async move {
                let _ = tg()
                    .send_message(
                        chat_id,
                        "⏰ QR hết hạn, đang tạo mã mới...",
                        thread_reply_opts(thread_id),
                    )
                    .await;
            })
        })),
        on_scanned: Some(Box::new(move |display_name| {
            Box::pin(async move {
                let mut opts = thread_reply_opts(thread_id);
                opts["parse_mode"] = json!("HTML");
                let _ = tg()
                    .send_message(
                        chat_id,
                        &format!(
                            "✅ Đã quét! Chờ xác nhận từ <b>{}</b>...",
                            escape_html(&display_name)
                        ),
                        opts,
                    )
                    .await;
            })
        })),
        on_declined: Some(Box::new(move || {
            Box::pin(async move {
                let _ = tg()
                    .send_message(
                        chat_id,
                        "❌ Đăng nhập bị từ chối trên điện thoại.",
                        thread_reply_opts(thread_id),
                    )
                    .await;
            })
        })),
        on_success: Some(Box::new(move || {
            Box::pin(async move {
                let _ = tg()
                    .send_message(
                        chat_id,
                        "🎉 Đăng nhập Zalo thành công! Bridge đang hoạt động.",
                        thread_reply_opts(thread_id),
                    )
                    .await;
            })
        })),
    };

    match trigger_qr_login(hooks).await {
        Ok(new_api) => {
            set_current_zalo_api(new_api.clone());
            if reset_member_cache {
                reset_member_cache_loaded();
            }
            invoke_on_zalo_login(new_api).await;
        }
        Err(err) => {
            if !is_session_cancelled(LoginKind::Web, &session_id) {
                let _ = tg()
                    .send_message(chat_id, &format!("❌ Đăng nhập thất bại: {err}"), msg_opts)
                    .await;
            }
        }
    }

    QR_LOGIN_IN_PROGRESS.store(false, Ordering::SeqCst);
    let mut guard = ACTIVE_WEB_SESSION.lock().unwrap();
    if guard.as_ref().map(|s| s.id.as_str()) == Some(session_id.as_str()) {
        *guard = None;
    }
}

pub async fn cmd_login(ctx: &Ctx, reset_member_cache: bool) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    let is_private = msg.chat.r#type == "private";
    let group_id = config::get().telegram.group_id;
    let is_from_group = msg.chat.id == group_id;
    if !is_private && !is_from_group {
        crate::log_info!(
            "[/login] Bỏ qua từ chat {} (không phải group {} hoặc DM)",
            msg.chat.id,
            group_id
        );
        return;
    }
    if !require_telegram_operator(ctx, "đăng nhập lại Zalo").await {
        return;
    }
    let Some(from) = ctx.from() else { return };
    let chat_id = msg.chat.id;
    let thread_id = if is_from_group {
        msg.message_thread_id
    } else {
        None
    };
    let requested_by = from.id;

    tokio::spawn(async move {
        run_web_login_flow(chat_id, thread_id, requested_by, reset_member_cache).await;
    });
}

pub async fn cmd_loginapp(ctx: &Ctx) {
    let Some(msg) = ctx.update.message.as_ref() else {
        return;
    };
    let is_private = msg.chat.r#type == "private";
    let is_from_group = msg.chat.id == config::get().telegram.group_id;
    if !is_private && !is_from_group {
        return;
    }
    if !require_telegram_operator(ctx, "đăng nhập lại Zalo").await {
        return;
    }
    let Some(from) = ctx.from() else { return };
    let chat_id = msg.chat.id;
    let thread_id = if is_from_group {
        msg.message_thread_id
    } else {
        None
    };
    let msg_opts = thread_reply_opts(thread_id);

    if APP_LOGIN_IN_PROGRESS.load(Ordering::SeqCst) {
        let _ = ctx
            .reply(
                "⏳ Đang có phiên đăng nhập App đang chạy. Vui lòng chờ...",
                msg_opts,
            )
            .await;
        return;
    }
    if QR_LOGIN_IN_PROGRESS.load(Ordering::SeqCst) {
        let _ = ctx
            .reply(
                "⏳ Đang có phiên đăng nhập Web đang chạy. Vui lòng chờ...",
                msg_opts,
            )
            .await;
        return;
    }

    if APP_LOGIN_IN_PROGRESS
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        let _ = ctx
            .reply(
                "⏳ Đang có phiên đăng nhập App đang chạy. Vui lòng chờ...",
                msg_opts,
            )
            .await;
        return;
    }

    let session = new_login_session(from.id);
    let session_id = session.id.clone();
    {
        let mut guard = ACTIVE_APP_SESSION.lock().unwrap();
        *guard = Some(session);
    }

    tokio::spawn(async move {
        let _ = tg()
            .send_message(
                chat_id,
                "🔄 Đang tạo mã QR Zalo (PC App API)...",
                thread_reply_opts(thread_id),
            )
            .await;

        let sid_qr = session_id.clone();
        let hooks = AppLoginHooks {
            on_qr_ready: Some(Box::new(move |image_path, _code| {
                let sid = sid_qr.clone();
                Box::pin(async move {
                    send_qr_photo(chat_id, thread_id, image_path, LoginKind::App, &sid).await
                })
            })),
            on_scanned: Some(Box::new(move |_| {
                Box::pin(async move {
                    let _ = tg()
                        .send_message(
                            chat_id,
                            "✅ Đã quét! Đang lấy thông tin đăng nhập...",
                            thread_reply_opts(thread_id),
                        )
                        .await;
                })
            })),
            on_success: Some(Box::new(move || {
                Box::pin(async move {
                    let _ = tg()
                        .send_message(
                            chat_id,
                            "🎉 Đăng nhập Zalo (App API) thành công! Bridge đang hoạt động.",
                            thread_reply_opts(thread_id),
                        )
                        .await;
                })
            })),
            ..Default::default()
        };

        match trigger_app_login(hooks).await {
            Ok(new_api) => {
                invalidate_app_session();
                reset_member_cache_loaded();
                set_current_zalo_api(new_api.clone());
                invoke_on_zalo_login(new_api).await;
            }
            Err(err) => {
                if !is_session_cancelled(LoginKind::App, &session_id) {
                    let _ = tg()
                        .send_message(
                            chat_id,
                            &format!("❌ Đăng nhập App thất bại: {err}"),
                            thread_reply_opts(thread_id),
                        )
                        .await;
                }
            }
        }

        APP_LOGIN_IN_PROGRESS.store(false, Ordering::SeqCst);
        let mut guard = ACTIVE_APP_SESSION.lock().unwrap();
        if guard.as_ref().map(|s| s.id.as_str()) == Some(session_id.as_str()) {
            *guard = None;
        }
    });
}

pub async fn handle_login_cancel_callback(ctx: &Ctx, data: &str) -> bool {
    let rest = if let Some(r) = data.strip_prefix("login_cancel:") {
        r
    } else if let Some(r) = data.strip_prefix("login:cancel:") {
        r
    } else if data == "login:cancel" {
        ""
    } else {
        return false;
    };

    let Some(from) = ctx.from() else {
        return true;
    };

    let mut parts = rest.splitn(2, ':');
    let kind_str = parts.next().unwrap_or("");
    let session_id = parts.next().unwrap_or("");
    let kind = LoginKind::parse(kind_str);

    let (matches_session, is_owner) = if let Some(k) = kind {
        let slot = match k {
            LoginKind::Web => &ACTIVE_WEB_SESSION,
            LoginKind::App => &ACTIVE_APP_SESSION,
        };
        let mut guard = slot.lock().unwrap();
        match guard.as_mut() {
            Some(s) if s.id == session_id => {
                if s.requested_by == from.id {
                    s.cancelled = true;
                    (true, true)
                } else {
                    (true, false)
                }
            }
            _ => (false, false),
        }
    } else {
        (false, false)
    };

    if !matches_session {
        let _ = ctx
            .answer_cb_query(Some("ℹ️ Phiên đăng nhập này đã kết thúc."), false)
            .await;
        let _ = ctx
            .edit_message_reply_markup(Some(json!({ "inline_keyboard": [] })))
            .await;
        return true;
    }

    if !is_owner {
        let _ = ctx
            .answer_cb_query(Some("⛔ Chỉ người tạo phiên mới có thể dừng."), true)
            .await;
        return true;
    }

    let stopped = match kind {
        Some(LoginKind::Web) => cancel_active_qr_login(),
        Some(LoginKind::App) => cancel_active_app_login(),
        None => false,
    };

    let _ = ctx
        .edit_message_reply_markup(Some(json!({ "inline_keyboard": [] })))
        .await;
    let _ = ctx
        .answer_cb_query(
            Some(if stopped {
                "🛑 Đã dừng phiên đăng nhập."
            } else {
                "ℹ️ Phiên đã kết thúc."
            }),
            false,
        )
        .await;

    if let Some(cb_msg) = super::callback_message(ctx) {
        let chat_id = cb_msg.chat.id;
        let thread_id = cb_msg.message_thread_id;
        let _ = tg()
            .send_message(
                chat_id,
                "🛑 Đã dừng phiên đăng nhập. Bạn có thể chạy phiên mới ngay.",
                thread_reply_opts(thread_id),
            )
            .await;
    }

    let _ = current_zalo_api();
    true
}
