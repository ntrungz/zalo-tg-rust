use crate::config;
use crate::log::{print_qr, status, Tone};
use crate::util::private_file::write_private_json_file;
use crate::util::shared_temp::{create_shared_temp_path, prepare_shared_temp_file};
use crate::zalo::zca::context::ZaloOptions;
use crate::zalo::zca::models::{Credentials, LoginQrEvent};
use crate::zalo::zca::{Zalo, ZaloApi};
use anyhow::{anyhow, bail, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::json;
use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Default)]
pub struct QRLoginHooks {
    pub on_qr_ready:
        Option<Box<dyn Fn(PathBuf, String) -> BoxFuture<'static, Result<()>> + Send + Sync>>,
    pub on_expired: Option<Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>>,
    pub on_scanned: Option<Box<dyn Fn(String) -> BoxFuture<'static, ()> + Send + Sync>>,
    pub on_declined: Option<Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>>,
    pub on_success: Option<Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>>,
}

static API_SINGLETON: Mutex<Option<Arc<ZaloApi>>> = Mutex::new(None);
static ACTIVE_QR_CANCEL: Mutex<Option<CancellationToken>> = Mutex::new(None);

pub fn current() -> Option<Arc<ZaloApi>> {
    API_SINGLETON.lock().unwrap().clone()
}

pub fn set_current(api: Option<Arc<ZaloApi>>) {
    *API_SINGLETON.lock().unwrap() = api;
}

pub fn cancel_active_qr_login() -> bool {
    let mut guard = ACTIVE_QR_CANCEL.lock().unwrap();
    if let Some(tok) = guard.take() {
        tok.cancel();
        true
    } else {
        false
    }
}

pub fn reset_zalo_api() {
    set_current(None);
}

fn save_credentials(creds: &Credentials) {
    let path = &config::get().zalo.credentials_path;
    let payload = json!({
        "imei": creds.imei,
        "cookie": creds.cookie,
        "userAgent": creds.user_agent,
    });
    match write_private_json_file(path, &payload) {
        Ok(()) => println!("[Zalo] Credentials saved → {}", path.display()),
        Err(err) => eprintln!("[Zalo] Failed to save credentials: {err}"),
    }
}

async fn run_qr_login(zalo: &Zalo, hooks: QRLoginHooks) -> Result<Arc<ZaloApi>> {
    let qr_image_path = create_shared_temp_path("zalo-tg", "zalo-qr", ".png");
    if let Some(parent) = qr_image_path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let cancel = CancellationToken::new();
    {
        let mut guard = ACTIVE_QR_CANCEL.lock().unwrap();
        if let Some(prev) = guard.replace(cancel.clone()) {
            prev.cancel();
        }
    }

    struct ActiveQrGuard;
    impl Drop for ActiveQrGuard {
        fn drop(&mut self) {
            *ACTIVE_QR_CANCEL.lock().unwrap() = None;
        }
    }
    let _active_guard = ActiveQrGuard;

    let hooks = Arc::new(hooks);
    let expired_count = Arc::new(AtomicUsize::new(0));
    let qr_delivery_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let cb_hooks = Arc::clone(&hooks);
    let cb_cancel = cancel.clone();
    let cb_expired = Arc::clone(&expired_count);
    let cb_dl_err = Arc::clone(&qr_delivery_error);

    let res = zalo
        .login_qr(Some(qr_image_path), cancel, move |event| {
            let hooks = Arc::clone(&cb_hooks);
            let cancel = cb_cancel.clone();
            let expired_count = Arc::clone(&cb_expired);
            let dl_err = Arc::clone(&cb_dl_err);
            async move {
                match event {
                    LoginQrEvent::QrCodeGenerated {
                        code,
                        image_base64,
                        image_path,
                    } => {
                        if !image_path.exists() && !image_base64.is_empty() {
                            let raw = image_base64
                                .split(',')
                                .last()
                                .unwrap_or(&image_base64)
                                .trim();
                            if let Ok(bytes) = B64.decode(raw) {
                                let _ = fs::write(&image_path, bytes);
                            }
                        }
                        prepare_shared_temp_file(&image_path);
                        print_qr(&code);
                        if let Some(on_qr_ready) = &hooks.on_qr_ready {
                            if let Err(err) = on_qr_ready(image_path, code).await {
                                eprintln!("[Zalo] QR delivery failed: {err}");
                                *dl_err.lock().unwrap() = Some(err.to_string());
                                cancel.cancel();
                            }
                        }
                    }
                    LoginQrEvent::QrCodeExpired => {
                        println!("\n[Zalo] QR hết hạn, đang tạo mã mới...");
                        if let Some(on_expired) = &hooks.on_expired {
                            on_expired().await;
                        }
                        let count = expired_count.fetch_add(1, Ordering::SeqCst) + 1;
                        if count > 2 {
                            cancel.cancel();
                        }
                    }
                    LoginQrEvent::QrCodeScanned { display_name } => {
                        status(
                            "zalo login",
                            &format!("QR scanned by \"{display_name}\""),
                            Tone::Success,
                        );
                        if let Some(on_scanned) = &hooks.on_scanned {
                            on_scanned(display_name).await;
                        }
                    }
                    LoginQrEvent::QrCodeDeclined => {
                        eprintln!("\n[Zalo] Đăng nhập bị từ chối.");
                        if let Some(on_declined) = &hooks.on_declined {
                            on_declined().await;
                        }
                        cancel.cancel();
                    }
                    LoginQrEvent::GotLoginInfo { credentials } => {
                        save_credentials(&credentials);
                        if let Some(on_success) = &hooks.on_success {
                            on_success().await;
                        }
                    }
                }
            }
        })
        .await;

    match res {
        Ok(api) => {
            status("zalo login", "authenticated successfully", Tone::Success);
            Ok(api)
        }
        Err(err) => {
            if let Some(detail) = qr_delivery_error.lock().unwrap().take() {
                return Err(anyhow!("Không thể gửi ảnh QR lên Telegram: {detail}"));
            }
            Err(err)
        }
    }
}

pub async fn get_zalo_api() -> Result<Arc<ZaloApi>> {
    if let Some(api) = current() {
        return Ok(api);
    }

    let cred_path = &config::get().zalo.credentials_path;
    if !cred_path.exists() {
        bail!(
            "Chưa có file credentials.json — hãy gửi /login trong Telegram để đăng nhập lần đầu."
        );
    }

    let raw = fs::read_to_string(cred_path)?;
    let credentials: Credentials = serde_json::from_str(&raw)?;
    let zalo = Zalo::new(ZaloOptions::default());

    status("zalo login", "loading saved credentials…", Tone::Info);
    let api = zalo.login(credentials).await?;
    status("zalo login", "saved session authenticated", Tone::Success);

    set_current(Some(api.clone()));
    Ok(api)
}

pub async fn trigger_qr_login(hooks: QRLoginHooks) -> Result<Arc<ZaloApi>> {
    reset_zalo_api();
    let zalo = Zalo::new(ZaloOptions::default());
    let api = run_qr_login(&zalo, hooks).await?;
    set_current(Some(api.clone()));
    Ok(api)
}
