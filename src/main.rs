#![allow(dead_code)]

pub mod config;
pub mod lifecycle;
pub mod log;
pub mod store;
pub mod telegram;
pub mod updater;
pub mod util;
pub mod zalo;

use crate::log::Tone;
use crate::zalo::zca::context::ZaloOptions;
use crate::zalo::zca::models::{CloseReason, Credentials, ThreadType, ZaloEvent};
use crate::zalo::zca::{Zalo, ZaloApi};
use serde_json::json;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

static ACTIVE_ZALO_API: LazyLock<Mutex<Option<Arc<ZaloApi>>>> = LazyLock::new(|| Mutex::new(None));
static RECONNECT_TASK: LazyLock<Mutex<Option<JoinHandle<()>>>> = LazyLock::new(|| Mutex::new(None));
static RECONNECT_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static BRIDGE_READY_ANNOUNCED: AtomicBool = AtomicBool::new(false);

async fn prune_left_group_topics(api: Arc<ZaloApi>) {
    match api.get_all_groups().await {
        Ok(groups) => {
            let active_group_ids: HashSet<String> = groups
                .get("gridVerMap")
                .and_then(|v| v.as_object())
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();

            let mut removed = Vec::new();
            for entry in store::topics().all() {
                if entry.r#type == 1 && !active_group_ids.contains(&entry.zalo_id) {
                    store::topics().remove(entry.topic_id);
                    removed.push(format!("{} ({})", entry.name, entry.zalo_id));
                }
            }
            if !removed.is_empty() {
                log::status(
                    "topics",
                    &format!("pruned {} stale mapping(s)", removed.len()),
                    Tone::Warn,
                );
            }
        }
        Err(err) => {
            log_warn!("[Boot] Could not prune stale group topics: {err}");
        }
    }
}

fn schedule_reconnect(delay_ms: u64) {
    if RECONNECT_IN_PROGRESS.load(Ordering::SeqCst) {
        return;
    }
    let mut guard = RECONNECT_TASK.lock().unwrap();
    if guard.is_some() {
        return;
    }
    let handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        {
            let mut g = RECONNECT_TASK.lock().unwrap();
            *g = None;
        }
        if RECONNECT_IN_PROGRESS
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                RECONNECT_IN_PROGRESS.store(false, Ordering::SeqCst);
            }
        }
        let _guard = ResetGuard;

        zalo::client::reset_zalo_api();
        match zalo::client::get_zalo_api().await {
            Ok(new_api) => {
                zalo::client::set_current(Some(new_api.clone()));
                start_zalo(new_api, true).await;
                let group_id = config::get().telegram.group_id;
                let _ = telegram::api::tg()
                    .send_message(
                        group_id,
                        "✅ Zalo đã kết nối lại và đang đồng bộ lại tin gần đây.",
                        json!({}),
                    )
                    .await;
                log::status("zalo", "reconnected and syncing", Tone::Success);
            }
            Err(err) => {
                log_error!("[Boot] Zalo reconnect failed: {err}");
                let group_id = config::get().telegram.group_id;
                let _ = telegram::api::tg()
                    .send_message(
                        group_id,
                        "⚠️ Kết nối lại Zalo thất bại. Hãy dùng <b>/login</b> để đăng nhập lại.",
                        json!({ "parse_mode": "HTML" }),
                    )
                    .await;
            }
        }
    });
    *guard = Some(handle);
}

fn start_zalo(api: Arc<ZaloApi>, is_reconnect: bool) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        *ACTIVE_ZALO_API.lock().unwrap() = Some(api.clone());
        if !is_reconnect {
            let api_clone = api.clone();
            tokio::spawn(async move {
                prune_left_group_topics(api_clone).await;
            });
        }

        zalo::handler::setup_zalo_handler(api.clone()).await;

        let mut rx = api.listener.subscribe();
        let monitor_api = api.clone();
        tokio::spawn(async move {
            let mut handled_connected = false;
            loop {
                match rx.recv().await {
                    Ok(ZaloEvent::Connected) => {
                        if is_reconnect && !handled_connected {
                            handled_connected = true;
                            monitor_api
                                .listener
                                .request_old_messages(ThreadType::User, None);
                            monitor_api
                                .listener
                                .request_old_messages(ThreadType::Group, None);
                            monitor_api
                                .listener
                                .request_old_reactions(ThreadType::User, None);
                            monitor_api
                                .listener
                                .request_old_reactions(ThreadType::Group, None);
                            log::status("sync", "catch-up requested after reconnect", Tone::Info);
                        }
                    }
                    Ok(ZaloEvent::Disconnected { code, reason })
                    | Ok(ZaloEvent::Closed { code, reason }) => {
                        let group_id = config::get().telegram.group_id;
                        match CloseReason::from_code(code) {
                            CloseReason::ManualClosure => {}
                            CloseReason::DuplicateConnection => {
                                log_warn!(
                                    "[Boot] Zalo disconnected: duplicate connection (code={code}, reason={reason})"
                                );
                                let _ = telegram::api::tg()
                                    .send_message(
                                        group_id,
                                        "⚠️ Zalo bị ngắt do đăng nhập trùng phiên (duplicate connection). Đóng phiên Zalo Web/PC khác rồi dùng <b>/login</b> nếu cần.",
                                        json!({ "parse_mode": "HTML" }),
                                    )
                                    .await;
                            }
                            CloseReason::KickConnection => {
                                log_warn!(
                                    "[Boot] Zalo disconnected: kicked connection (code={code}, reason={reason})"
                                );
                                let _ = telegram::api::tg()
                                    .send_message(
                                        group_id,
                                        "⚠️ Zalo đã ngắt phiên bridge (kick connection). Vui lòng đăng nhập lại bằng <b>/login</b>.",
                                        json!({ "parse_mode": "HTML" }),
                                    )
                                    .await;
                            }
                            _ => {
                                log_warn!(
                                    "[Boot] Zalo disconnected (code={code}, reason={reason}), reconnecting in 5 s…"
                                );
                                let _ = telegram::api::tg()
                                    .send_message(
                                        group_id,
                                        "⚠️ Zalo bị ngắt kết nối, đang thử kết nối lại…",
                                        json!({}),
                                    )
                                    .await;
                                schedule_reconnect(5_000);
                            }
                        }
                        break;
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        log_warn!("[Boot] Zalo lifecycle monitor lagged ({skipped} events)");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        api.listener.start();
        log::status(
            "zalo",
            &format!("listener {}started", if is_reconnect { "re" } else { "" }),
            Tone::Success,
        );
        if !BRIDGE_READY_ANNOUNCED.swap(true, Ordering::SeqCst) {
            log::status("bridge", "ready · forwarding active", Tone::Success);
            log::section("LIVE ACTIVITY");
        }
    })
}

async fn run_check_telegram() -> i32 {
    let _cfg = config::get();
    match telegram::api::tg().get_me().await {
        Ok(me) => {
            let uname = me.username.unwrap_or_else(|| "(no username)".to_string());
            println!("Telegram OK: @{uname} (id={})", me.id);
            0
        }
        Err(err) => {
            eprintln!("Telegram check failed: {err}");
            1
        }
    }
}

async fn run_check_zalo() -> i32 {
    let cfg = config::get();
    let cred_path = &cfg.zalo.credentials_path;
    if !cred_path.exists() {
        eprintln!(
            "Zalo check failed: credentials file missing at {}",
            cred_path.display()
        );
        return 1;
    }

    let raw = match std::fs::read_to_string(cred_path) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("Zalo check failed: cannot read credentials: {err}");
            return 1;
        }
    };
    let creds: Credentials = match serde_json::from_str(&raw) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("Zalo check failed: invalid credentials JSON: {err}");
            return 1;
        }
    };

    let zalo = Zalo::new(ZaloOptions::default());
    let api = match zalo.login(creds).await {
        Ok(api) => api,
        Err(err) => {
            eprintln!("Zalo login failed: {err}");
            return 1;
        }
    };

    let own_id = api.get_own_id().to_string();
    let acct = api.fetch_account_info().await;
    let groups = api.get_all_groups().await;
    let user_info = api.get_user_info(std::slice::from_ref(&own_id)).await;

    let group_count = match &groups {
        Ok(val) => val
            .get("gridVerMap")
            .and_then(|v| v.as_object())
            .map(|m| m.len())
            .unwrap_or(0),
        Err(err) => {
            eprintln!("Zalo getAllGroups failed: {err}");
            return 1;
        }
    };

    let display_name = acct
        .as_ref()
        .ok()
        .and_then(|a| {
            a.get("profile")
                .and_then(|p| p.get("displayName").or_else(|| p.get("zaloName")))
                .or_else(|| a.get("displayName").or_else(|| a.get("zaloName")))
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            user_info.as_ref().ok().and_then(|u| {
                u.get("changed_profiles")
                    .and_then(|cp| cp.get(&own_id))
                    .and_then(|p| p.get("displayName").or_else(|| p.get("zaloName")))
                    .and_then(|v| v.as_str())
            })
        })
        .unwrap_or("(unknown)");

    if let Err(err) = &acct {
        eprintln!("Warning: fetchAccountInfo failed: {err}");
    }
    if let Err(err) = &user_info {
        eprintln!("Warning: getUserInfo failed: {err}");
    }

    println!("Zalo OK: own_id={own_id}, name=\"{display_name}\", groups={group_count}");
    0
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--check-telegram") {
        let code = run_check_telegram().await;
        std::process::exit(code);
    }
    if args.iter().any(|a| a == "--check-zalo") {
        let code = run_check_zalo().await;
        std::process::exit(code);
    }

    let cfg = config::get();
    let version = env!("CARGO_PKG_VERSION");

    log::section(&format!("zalo-tg v{version}"));
    log::section("STARTUP");
    log::status(
        "runtime",
        &format!("rust · pid {}", std::process::id()),
        Tone::Muted,
    );
    let (user_count, _) = store::user_cache().stats();
    let topic_count = store::topics().all().len();
    log::status(
        "cache",
        &format!("{user_count} users · {topic_count} topics restored"),
        Tone::Muted,
    );

    updater::start_update_checker();

    telegram::handler::setup_telegram_handler(|new_api| async move {
        start_zalo(new_api, true).await;
    });

    lifecycle::register_shutdown_handler(|reason, exit_code| async move {
        log::status(
            "shutdown",
            &format!("{reason} · exit {exit_code}"),
            Tone::Warn,
        );
        if let Some(handle) = RECONNECT_TASK.lock().unwrap().take() {
            handle.abort();
        }
        if let Some(api) = ACTIVE_ZALO_API.lock().unwrap().take() {
            api.listener.stop();
        }
        telegram::bot::stop_polling().await;
        store::flush_all();
        tokio::time::sleep(Duration::from_millis(200)).await;
        std::process::exit(exit_code);
    });

    tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            lifecycle::request_shutdown("Received SIGINT", 0).await;
        }
    });

    #[cfg(unix)]
    tokio::spawn(async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            if sigterm.recv().await.is_some() {
                lifecycle::request_shutdown("Received SIGTERM", 0).await;
            }
        }
    });

    log::status("bridge", "starting services…", Tone::Info);

    let group_id = cfg.telegram.group_id;
    telegram::bot::start_polling(move || async move {
        log::status("telegram", "polling connected", Tone::Success);

        tokio::spawn(async {
            match telegram::bot::sync_telegram_commands().await {
                Ok(()) => log::status("commands", "menu synchronized", Tone::Success),
                Err(err) => log_warn!("[Boot] Failed to sync Telegram commands: {err}"),
            }
        });

        tokio::spawn(async move {
            match zalo::client::get_zalo_api().await {
                Ok(api) => {
                    zalo::client::set_current(Some(api.clone()));
                    start_zalo(api, false).await;
                }
                Err(err) => {
                    log_warn!("[Boot] Zalo auto-login failed: {err}");
                    let _ = telegram::api::tg()
                        .send_message(
                            group_id,
                            "⚠️ Chưa đăng nhập Zalo. Gửi <b>/login</b> để đăng nhập.",
                            json!({ "parse_mode": "HTML" }),
                        )
                        .await;
                }
            }
        });
    })
    .await;
}
