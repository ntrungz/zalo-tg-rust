pub mod api;
pub mod context;
pub mod cookies;
pub mod crypto;
pub mod http;
pub mod listener;
pub mod models;

use anyhow::{anyhow, bail, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use context::{ZaloContext, ZaloOptions};
use cookies::CookieJar;
use crypto::{decrypt_resp, generate_zalo_uuid, get_sign_key, ParamsEncryptor};
use http::{build_http_client, encode_form_body, make_url, request};
use listener::Listener;
use models::*;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, REFERER};
use reqwest::{Body, Method};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const DEFAULT_QR_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:133.0) Gecko/20100101 Firefox/133.0";

pub struct Zalo {
    pub options: ZaloOptions,
}

impl Zalo {
    pub fn new(options: ZaloOptions) -> Self {
        Self { options }
    }

    pub async fn login(&self, credentials: Credentials) -> Result<Arc<ZaloApi>> {
        if credentials.imei.is_empty()
            || credentials.user_agent.is_empty()
            || credentials.cookie.is_null()
        {
            return Err(ZaloApiError {
                message: "Missing required params".to_string(),
                code: None,
            }
            .into());
        }

        let cookie = CookieJar::from_json_value(&credentials.cookie)?;
        let http_client = build_http_client()?;
        let language = credentials.language.unwrap_or_else(|| "vi".to_string());

        let temp_ctx = ZaloContext {
            options: self.options.clone(),
            imei: credentials.imei.clone(),
            user_agent: credentials.user_agent.clone(),
            language: language.clone(),
            cookie,
            secret_key: String::new(),
            uid: String::new(),
            settings: Value::Null,
            extra_ver: Value::Null,
            login_info: Value::Null,
            zpw_service_map: Value::Null,
            zpw_ws: Vec::new(),
            http_client,
            upload_callbacks: Mutex::new(HashMap::new()),
        };

        let login_data = fetch_login_info(&temp_ctx).await?;
        let server_info = fetch_server_info(&temp_ctx).await?;

        let login_info = login_data
            .get("data")
            .cloned()
            .ok_or_else(|| ZaloApiError {
                message: "Đăng nhập thất bại".to_string(),
                code: None,
            })?;

        let secret_key = login_info
            .get("zpw_enk")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ZaloApiError {
                message: "Khởi tạo ngữ cảnh thất bại.".to_string(),
                code: None,
            })?
            .to_string();

        let uid = login_info
            .get("uid")
            .map(val_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ZaloApiError {
                message: "Missing uid in loginInfo".to_string(),
                code: None,
            })?;

        // Zalo currently responds with setttings instead of settings; fall back cleanly.
        let settings = server_info
            .get("setttings")
            .or_else(|| server_info.get("settings"))
            .cloned()
            .unwrap_or(Value::Null);
        let extra_ver = server_info.get("extra_ver").cloned().unwrap_or(Value::Null);
        let zpw_service_map = login_info
            .get("zpw_service_map_v3")
            .cloned()
            .unwrap_or(Value::Null);
        let zpw_ws = login_info
            .get("zpw_ws")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();

        let ctx = Arc::new(ZaloContext {
            options: temp_ctx.options,
            imei: temp_ctx.imei,
            user_agent: temp_ctx.user_agent,
            language: temp_ctx.language,
            cookie: temp_ctx.cookie,
            secret_key,
            uid,
            settings,
            extra_ver,
            login_info,
            zpw_service_map,
            zpw_ws,
            http_client: temp_ctx.http_client,
            upload_callbacks: Mutex::new(HashMap::new()),
        });

        let listener = Listener::new(ctx.clone());
        Ok(Arc::new(ZaloApi { ctx, listener }))
    }

    pub async fn login_qr<F, Fut>(
        &self,
        qr_path: Option<PathBuf>,
        cancel: CancellationToken,
        callback: F,
    ) -> Result<Arc<ZaloApi>>
    where
        F: Fn(LoginQrEvent) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let user_agent = DEFAULT_QR_UA.to_string();
        let language = "vi".to_string();

        loop {
            if cancel.is_cancelled() {
                bail!("QR login aborted");
            }

            let ctx = ZaloContext {
                options: self.options.clone(),
                imei: String::new(),
                user_agent: user_agent.clone(),
                language: language.clone(),
                cookie: CookieJar::new(),
                secret_key: String::new(),
                uid: String::new(),
                settings: Value::Null,
                extra_ver: Value::Null,
                login_info: Value::Null,
                zpw_service_map: Value::Null,
                zpw_ws: Vec::new(),
                http_client: build_http_client()?,
                upload_callbacks: Mutex::new(HashMap::new()),
            };

            let login_version = qr_load_login_page(&ctx).await?;
            let _ = qr_get_login_info(&ctx, &login_version).await;
            let _ = qr_verify_client(&ctx, &login_version).await;
            let qr_gen = qr_generate(&ctx, &login_version).await?;
            let qr_data = qr_gen.get("data").ok_or_else(|| ZaloApiError {
                message: format!("Unable to generate QRCode: {qr_gen}"),
                code: None,
            })?;
            let code = qr_data
                .get("code")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("Missing QR code"))?
                .to_string();
            let raw_img = qr_data
                .get("image")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("Missing QR image"))?;
            let image_base64 = raw_img
                .strip_prefix("data:image/png;base64,")
                .unwrap_or(raw_img)
                .to_string();

            let effective_path = qr_path.clone().unwrap_or_else(|| PathBuf::from("qr.png"));
            if let Some(ref p) = qr_path {
                if let Some(parent) = p.parent() {
                    if !parent.as_os_str().is_empty() {
                        let _ = tokio::fs::create_dir_all(parent).await;
                    }
                }
                let png_bytes = BASE64.decode(image_base64.trim())?;
                tokio::fs::write(p, png_bytes).await?;
            }

            callback(LoginQrEvent::QrCodeGenerated {
                code: code.clone(),
                image_base64,
                image_path: effective_path,
            })
            .await;

            let flow = async {
                let scan_res = qr_waiting_scan(&ctx, &login_version, &code).await?;
                let display_name = scan_res
                    .pointer("/data/display_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();

                callback(LoginQrEvent::QrCodeScanned { display_name }).await;

                let confirm_res = qr_waiting_confirm(&ctx, &login_version, &code).await?;
                let err_code = confirm_res
                    .get("error_code")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(-1);
                if err_code == -13 {
                    callback(LoginQrEvent::QrCodeDeclined).await;
                    return Err(anyhow::Error::new(ZaloApiError {
                        message: "QRCode login declined".to_string(),
                        code: Some(-13),
                    }));
                } else if err_code != 0 {
                    return Err(anyhow::Error::new(ZaloApiError {
                        message: format!("QR confirm error: {confirm_res}"),
                        code: Some(err_code),
                    }));
                }

                qr_check_session(&ctx).await?;
                let user_info = qr_get_user_info(&ctx).await?;
                let logged = user_info
                    .pointer("/data/logged")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !logged {
                    return Err(anyhow::Error::new(ZaloApiError {
                        message: "Can't login".to_string(),
                        code: None,
                    }));
                }

                Ok(())
            };

            let outcome = tokio::select! {
                _ = cancel.cancelled() => {
                    bail!("QR login aborted");
                }
                _ = tokio::time::sleep(Duration::from_secs(100)) => {
                    callback(LoginQrEvent::QrCodeExpired).await;
                    continue;
                }
                res = flow => res,
            };

            outcome?;

            let imei = generate_zalo_uuid(&user_agent);
            let credentials = Credentials {
                imei,
                cookie: ctx.cookie.to_json_value(),
                user_agent,
                language: Some(language),
            };
            callback(LoginQrEvent::GotLoginInfo {
                credentials: credentials.clone(),
            })
            .await;

            return self.login(credentials).await;
        }
    }
}

async fn fetch_login_info(ctx: &ZaloContext) -> Result<Value> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let data = json!({
        "computer_name": "Web",
        "imei": ctx.imei,
        "language": ctx.language,
        "ts": now_ms,
    });
    let encryptor = ParamsEncryptor::new(ctx.options.api_type, &ctx.imei, now_ms)?;
    let encoded_data =
        ParamsEncryptor::encode_aes_utf8_key(&encryptor.encrypt_key, &data.to_string(), false)?;

    let mut params: Vec<(&str, String)> = encryptor.get_params();
    params.push(("params", encoded_data));
    params.push(("type", ctx.options.api_type.to_string()));
    params.push(("client_version", ctx.options.api_version.to_string()));

    let signkey = get_sign_key("getlogininfo", &params);
    params.push(("signkey", signkey));
    params.push(("nretry", "0".to_string()));

    let url = make_url(
        ctx,
        "https://wpa.chat.zalo.me/api/login/getLoginInfo",
        &params,
        true,
    )?;
    let resp = request(ctx, &url, Method::GET, None, None, false).await?;
    if !resp.status().is_success() {
        return Err(ZaloApiError {
            message: format!("Failed to fetch login info: {}", resp.status()),
            code: None,
        }
        .into());
    }
    let json_val: Value = resp.json().await?;
    let enc_str = json_val
        .get("data")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ZaloApiError {
            message: "Missing encrypted login data".to_string(),
            code: json_val.get("error_code").and_then(|v| v.as_i64()),
        })?;
    let decrypted = decrypt_resp(&encryptor.encrypt_key, enc_str)?;
    if decrypted.is_string() || decrypted.is_null() {
        return Err(ZaloApiError {
            message: "Failed to decrypt login info".to_string(),
            code: None,
        }
        .into());
    }
    Ok(decrypted)
}

async fn fetch_server_info(ctx: &ZaloContext) -> Result<Value> {
    let api_type_str = ctx.options.api_type.to_string();
    let api_ver_str = ctx.options.api_version.to_string();
    let sign_params = vec![
        ("imei", ctx.imei.clone()),
        ("type", api_type_str.clone()),
        ("client_version", api_ver_str.clone()),
        ("computer_name", "Web".to_string()),
    ];
    let signkey = get_sign_key("getserverinfo", &sign_params);
    let mut query_params = sign_params;
    query_params.push(("signkey", signkey));

    let url = make_url(
        ctx,
        "https://wpa.chat.zalo.me/api/login/getServerInfo",
        &query_params,
        false,
    )?;
    let resp = request(ctx, &url, Method::GET, None, None, false).await?;
    if !resp.status().is_success() {
        return Err(ZaloApiError {
            message: format!("Failed to fetch server info: {}", resp.status()),
            code: None,
        }
        .into());
    }
    let json_val: Value = resp.json().await?;
    let data = json_val.get("data").cloned().filter(|v| !v.is_null());
    data.ok_or_else(|| {
        let msg = json_val
            .get("error_message")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown error");
        ZaloApiError {
            message: format!("Failed to fetch server info: {msg}"),
            code: json_val.get("error_code").and_then(|v| v.as_i64()),
        }
        .into()
    })
}

fn qr_common_headers(referer: &str, accept: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(accept) {
        h.insert(ACCEPT, v);
    }
    h.insert(
        ACCEPT_LANGUAGE,
        HeaderValue::from_static("vi-VN,vi;q=0.9,fr-FR;q=0.8,fr;q=0.7,en-US;q=0.6,en;q=0.5"),
    );
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    if let Ok(v) = HeaderValue::from_str(referer) {
        h.insert(REFERER, v);
    }
    h
}

async fn qr_load_login_page(ctx: &ZaloContext) -> Result<String> {
    let h = qr_common_headers(
        "https://chat.zalo.me/",
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8",
    );
    let resp = request(
        ctx,
        "https://id.zalo.me/account?continue=https%3A%2F%2Fchat.zalo.me%2F",
        Method::GET,
        Some(h),
        None,
        false,
    )
    .await?;
    let html = resp.text().await?;
    let re = Regex::new(r"https://stc-zlogin\.zdn\.vn/main-([\d.]+)\.js")?;
    let cap = re
        .captures(&html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| ZaloApiError {
            message: "Cannot get API login version".to_string(),
            code: None,
        })?;
    Ok(cap)
}

async fn qr_get_login_info(ctx: &ZaloContext, version: &str) -> Result<Value> {
    let h = qr_common_headers(
        "https://id.zalo.me/account?continue=https%3A%2F%2Fzalo.me%2Fpc",
        "*/*",
    );
    let body = encode_form_body(&[("continue", "https://zalo.me/pc"), ("v", version)]);
    let resp = request(
        ctx,
        "https://id.zalo.me/account/logininfo",
        Method::POST,
        Some(h),
        Some(Body::from(body)),
        false,
    )
    .await?;
    Ok(resp.json().await?)
}

async fn qr_verify_client(ctx: &ZaloContext, version: &str) -> Result<Value> {
    let h = qr_common_headers(
        "https://id.zalo.me/account?continue=https%3A%2F%2Fzalo.me%2Fpc",
        "*/*",
    );
    let body = encode_form_body(&[
        ("type", "device"),
        ("continue", "https://zalo.me/pc"),
        ("v", version),
    ]);
    let resp = request(
        ctx,
        "https://id.zalo.me/account/verify-client",
        Method::POST,
        Some(h),
        Some(Body::from(body)),
        false,
    )
    .await?;
    Ok(resp.json().await?)
}

async fn qr_generate(ctx: &ZaloContext, version: &str) -> Result<Value> {
    let h = qr_common_headers(
        "https://id.zalo.me/account?continue=https%3A%2F%2Fzalo.me%2Fpc",
        "*/*",
    );
    let body = encode_form_body(&[("continue", "https://zalo.me/pc"), ("v", version)]);
    let resp = request(
        ctx,
        "https://id.zalo.me/account/authen/qr/generate",
        Method::POST,
        Some(h),
        Some(Body::from(body)),
        false,
    )
    .await?;
    Ok(resp.json().await?)
}

async fn qr_waiting_scan(ctx: &ZaloContext, version: &str, code: &str) -> Result<Value> {
    loop {
        let h = qr_common_headers(
            "https://id.zalo.me/account?continue=https%3A%2F%2Fchat.zalo.me%2F",
            "*/*",
        );
        let body = encode_form_body(&[
            ("code", code),
            ("continue", "https://chat.zalo.me/"),
            ("v", version),
        ]);
        let resp = request(
            ctx,
            "https://id.zalo.me/account/authen/qr/waiting-scan",
            Method::POST,
            Some(h),
            Some(Body::from(body)),
            false,
        )
        .await?;
        let data: Value = resp.json().await?;
        if data.get("error_code").and_then(|v| v.as_i64()) == Some(8) {
            continue;
        }
        return Ok(data);
    }
}

async fn qr_waiting_confirm(ctx: &ZaloContext, version: &str, code: &str) -> Result<Value> {
    loop {
        let h = qr_common_headers(
            "https://id.zalo.me/account?continue=https%3A%2F%2Fchat.zalo.me%2F",
            "*/*",
        );
        let body = encode_form_body(&[
            ("code", code),
            ("gToken", ""),
            ("gAction", "CONFIRM_QR"),
            ("continue", "https://chat.zalo.me/"),
            ("v", version),
        ]);
        let resp = request(
            ctx,
            "https://id.zalo.me/account/authen/qr/waiting-confirm",
            Method::POST,
            Some(h),
            Some(Body::from(body)),
            false,
        )
        .await?;
        let data: Value = resp.json().await?;
        if data.get("error_code").and_then(|v| v.as_i64()) == Some(8) {
            continue;
        }
        return Ok(data);
    }
}

async fn qr_check_session(ctx: &ZaloContext) -> Result<()> {
    let h = qr_common_headers(
        "https://id.zalo.me/account?continue=https%3A%2F%2Fchat.zalo.me%2F",
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8",
    );
    let resp = request(
        ctx,
        "https://id.zalo.me/account/checksession?continue=https%3A%2F%2Fchat.zalo.me%2Findex.html",
        Method::GET,
        Some(h),
        None,
        false,
    )
    .await?;
    if !resp.status().is_success() {
        return Err(ZaloApiError {
            message: format!("checksession failed: {}", resp.status()),
            code: None,
        }
        .into());
    }
    Ok(())
}

async fn qr_get_user_info(ctx: &ZaloContext) -> Result<Value> {
    let h = qr_common_headers("https://chat.zalo.me/", "*/*");
    let resp = request(
        ctx,
        "https://jr.chat.zalo.me/jr/userinfo",
        Method::GET,
        Some(h),
        None,
        false,
    )
    .await?;
    Ok(resp.json().await?)
}

pub struct ZaloApi {
    pub ctx: Arc<ZaloContext>,
    pub listener: Listener,
}

impl ZaloApi {
    pub fn get_own_id(&self) -> &str {
        &self.ctx.uid
    }

    pub async fn send_message(
        &self,
        content: impl Into<MessageContent>,
        thread_id: &str,
        thread_type: ThreadType,
    ) -> Result<Value> {
        api::messages::send_message(&self.ctx, content.into(), thread_id, thread_type).await
    }

    pub async fn upload_attachment(
        &self,
        sources: Vec<AttachmentSource>,
        thread_id: &str,
        thread_type: ThreadType,
    ) -> Result<Vec<Value>> {
        api::attachments::upload_attachment(&self.ctx, sources, thread_id, thread_type).await
    }

    pub async fn send_voice(
        &self,
        options: SendVoiceOptions,
        thread_id: &str,
        thread_type: ThreadType,
    ) -> Result<Value> {
        api::messages::send_voice(&self.ctx, options, thread_id, thread_type).await
    }

    pub async fn send_video(
        &self,
        options: SendVideoOptions,
        thread_id: &str,
        thread_type: ThreadType,
    ) -> Result<Value> {
        api::messages::send_video(&self.ctx, options, thread_id, thread_type).await
    }

    pub async fn undo(
        &self,
        payload: UndoOptions,
        thread_id: &str,
        thread_type: ThreadType,
    ) -> Result<Value> {
        api::messages::undo(&self.ctx, payload, thread_id, thread_type).await
    }

    pub async fn add_reaction(&self, icon: Reactions, dest: ReactionDest) -> Result<Value> {
        api::messages::add_reaction(&self.ctx, icon, dest).await
    }

    pub async fn get_user_info(&self, user_ids: &[String]) -> Result<Value> {
        api::users::get_user_info(&self.ctx, user_ids).await
    }

    pub async fn get_group_info(&self, group_ids: &[String]) -> Result<Value> {
        api::groups::get_group_info(&self.ctx, group_ids).await
    }

    pub async fn get_all_groups(&self) -> Result<Value> {
        api::groups::get_all_groups(&self.ctx).await
    }

    pub async fn get_all_friends(&self, count: Option<u32>, page: Option<u32>) -> Result<Value> {
        api::users::get_all_friends(&self.ctx, count, page).await
    }

    pub async fn get_mute(&self) -> Result<Value> {
        api::users::get_mute(&self.ctx).await
    }

    pub async fn get_alias_list(&self, count: Option<u32>, page: Option<u32>) -> Result<Value> {
        api::users::get_alias_list(&self.ctx, count, page).await
    }

    pub async fn find_user(&self, phone_number: &str) -> Result<Value> {
        api::users::find_user(&self.ctx, phone_number).await
    }

    pub async fn find_user_by_username(&self, username: &str) -> Result<Value> {
        api::users::find_user_by_username(&self.ctx, username).await
    }

    pub async fn fetch_account_info(&self) -> Result<Value> {
        api::users::fetch_account_info(&self.ctx).await
    }

    pub async fn accept_friend_request(&self, user_id: &str) -> Result<Value> {
        api::friends::accept_friend_request(&self.ctx, user_id).await
    }

    pub async fn reject_friend_request(&self, user_id: &str) -> Result<Value> {
        api::friends::reject_friend_request(&self.ctx, user_id).await
    }

    pub async fn undo_friend_request(&self, user_id: &str) -> Result<Value> {
        api::friends::undo_friend_request(&self.ctx, user_id).await
    }

    pub async fn send_friend_request(&self, msg: &str, user_id: &str) -> Result<Value> {
        api::friends::send_friend_request(&self.ctx, msg, user_id).await
    }

    pub async fn get_sent_friend_request(&self) -> Result<Value> {
        api::friends::get_sent_friend_request(&self.ctx).await
    }

    pub async fn get_friend_request_status(&self, user_id: &str) -> Result<Value> {
        api::friends::get_friend_request_status(&self.ctx, user_id).await
    }

    pub async fn get_friend_recommendations(&self) -> Result<Value> {
        api::friends::get_friend_recommendations(&self.ctx).await
    }

    pub async fn leave_group(&self, group_id: &str, silent: Option<bool>) -> Result<Value> {
        api::groups::leave_group(&self.ctx, group_id, silent).await
    }

    pub async fn join_group_link(&self, link: &str) -> Result<Value> {
        api::groups::join_group_link(&self.ctx, link).await
    }

    pub async fn join_group_invite_box(&self, group_id: &str) -> Result<Value> {
        api::groups::join_group_invite_box(&self.ctx, group_id).await
    }

    pub async fn get_group_link_info(&self, link: &str) -> Result<Value> {
        api::groups::get_group_link_info(&self.ctx, link).await
    }

    pub async fn get_group_invite_box_list(
        &self,
        params: Option<GroupInviteBoxListParams>,
    ) -> Result<Value> {
        api::groups::get_group_invite_box_list(&self.ctx, params).await
    }

    pub async fn review_pending_member_request(
        &self,
        params: ReviewPendingMemberOptions,
        group_id: &str,
    ) -> Result<Value> {
        api::groups::review_pending_member_request(&self.ctx, params, group_id).await
    }

    pub async fn create_poll(&self, options: CreatePollOptions, group_id: &str) -> Result<Value> {
        api::polls::create_poll(&self.ctx, options, group_id).await
    }

    pub async fn get_poll_detail(&self, poll_id: i64) -> Result<Value> {
        api::polls::get_poll_detail(&self.ctx, poll_id).await
    }

    pub async fn vote_poll(&self, poll_id: i64, option_ids: Vec<i64>) -> Result<Value> {
        api::polls::vote_poll(&self.ctx, poll_id, option_ids).await
    }

    pub async fn lock_poll(&self, poll_id: i64) -> Result<Value> {
        api::polls::lock_poll(&self.ctx, poll_id).await
    }

    pub async fn get_stickers_detail(&self, sticker_ids: &[i64]) -> Result<Value> {
        api::stickers::get_stickers_detail(&self.ctx, sticker_ids).await
    }

    pub async fn get_sticker_category_detail(&self, category_id: i64) -> Result<Value> {
        api::stickers::get_sticker_category_detail(&self.ctx, category_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zalo::zca::api::groups::build_get_group_info_spec;
    use crate::zalo::zca::api::messages::{
        build_add_reaction_spec, build_send_message_text_spec, build_send_video_spec,
        build_send_voice_spec, build_undo_spec,
    };
    use crate::zalo::zca::api::polls::{build_create_poll_spec, build_vote_poll_spec};
    use crate::zalo::zca::api::users::build_get_user_info_spec;
    use crate::zalo::zca::crypto::decode_aes;
    use crate::zalo::zca::http::RequestSpec;
    use crate::zalo::zca::listener::{encode_ws_frame, parse_ws_header};
    use percent_encoding::percent_decode_str;
    use url::Url;

    const CAPTURES_JSON: &str = include_str!(
        "/home/opc/.gemini/antigravity/brain/04fcaaf9-d53f-48ed-a990-fa4dfd090c8e/scratch/ts-ref/captures.json"
    );

    fn test_ctx() -> ZaloContext {
        ZaloContext {
            options: ZaloOptions::default(),
            imei: "fixed-imei-uuid".to_string(),
            user_agent: "TestUA".to_string(),
            language: "vi".to_string(),
            cookie: CookieJar::new(),
            secret_key: "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=".to_string(),
            uid: "111222".to_string(),
            settings: Value::Null,
            extra_ver: json!({ "phonebook": 123 }),
            login_info: Value::Null,
            zpw_service_map: json!({
                "chat": ["https://tt-chat1-wpa.chat.zalo.me"],
                "group": ["https://tt-group-wpa.chat.zalo.me"],
                "reaction": ["https://tt-reaction-wpa.chat.zalo.me"],
                "file": ["https://tt-files-wpa.chat.zalo.me"],
                "profile": ["https://tt-profile-wpa.chat.zalo.me"],
                "sticker": ["https://tt-sticker-wpa.chat.zalo.me"],
            }),
            zpw_ws: vec!["wss://ws.chat.zalo.me".to_string()],
            http_client: build_http_client().unwrap(),
            upload_callbacks: Mutex::new(HashMap::new()),
        }
    }

    fn extract_encrypted_params(method: &str, url_str: &str, body: Option<&str>) -> String {
        if method == "POST" {
            let b = body.expect("POST capture must have body");
            let encoded = b
                .strip_prefix("params=")
                .expect("body must start with params=");
            percent_decode_str(encoded)
                .decode_utf8()
                .unwrap()
                .into_owned()
        } else {
            let url = Url::parse(url_str).unwrap();
            url.query_pairs()
                .find(|(k, _)| k == "params")
                .map(|(_, v)| v.into_owned())
                .expect("GET URL must contain params")
        }
    }

    fn assert_matches_capture(ctx: &ZaloContext, caps: &[Value], name: &str, spec: &RequestSpec) {
        let cap = caps
            .iter()
            .find(|c| c["name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("missing capture {name}"));
        let req = cap["requests"].as_array().unwrap().last().unwrap();

        assert_eq!(
            spec.method,
            req["method"].as_str().unwrap(),
            "{name} method"
        );
        assert_eq!(spec.url, req["url"].as_str().unwrap(), "{name} url");

        let cap_enc = extract_encrypted_params(
            req["method"].as_str().unwrap(),
            req["url"].as_str().unwrap(),
            req["body"].as_str(),
        );
        let spec_body_str = spec.form.as_ref().map(|pairs| {
            encode_form_body(
                &pairs
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect::<Vec<_>>(),
            )
        });
        let spec_enc = extract_encrypted_params(&spec.method, &spec.url, spec_body_str.as_deref());

        let cap_json: Value =
            serde_json::from_str(&decode_aes(&ctx.secret_key, &cap_enc).unwrap()).unwrap();
        let spec_json: Value =
            serde_json::from_str(&decode_aes(&ctx.secret_key, &spec_enc).unwrap()).unwrap();
        assert_eq!(spec_json, cap_json, "{name} decrypted params mismatch");
    }

    #[test]
    fn test_captures_all_11_requests() {
        let ctx = test_ctx();
        let caps: Vec<Value> = serde_json::from_str(CAPTURES_JSON).unwrap();
        let fixed_ts = 1_700_000_000_000_i64;

        let spec = build_send_message_text_spec(
            &ctx,
            &MessageContent::from("Hello world"),
            "222333",
            ThreadType::User,
            fixed_ts,
        )
        .unwrap();
        assert_matches_capture(&ctx, &caps, "sendMessage_plain", &spec);

        let spec = build_send_message_text_spec(
            &ctx,
            &MessageContent {
                msg: "@Alice bold".to_string(),
                mentions: vec![SendMessageMention {
                    pos: 0,
                    uid: "555".to_string(),
                    len: 6,
                }],
                styles: vec![MessageStyle {
                    start: 7,
                    len: 4,
                    st: "b".to_string(),
                }],
                ..Default::default()
            },
            "888999",
            ThreadType::Group,
            fixed_ts,
        )
        .unwrap();
        assert_matches_capture(&ctx, &caps, "sendMessage_group_mentions_styles", &spec);

        let spec = build_send_message_text_spec(
            &ctx,
            &MessageContent {
                msg: "reply text".to_string(),
                quote: Some(SendMessageQuote {
                    content: Value::String("original".to_string()),
                    msg_type: "webchat".to_string(),
                    uid_from: "555".to_string(),
                    msg_id: "1001".to_string(),
                    cli_msg_id: "2002".to_string(),
                    ts: "1700000000000".to_string(),
                    ttl: 0,
                    property_ext: Value::Null,
                }),
                ..Default::default()
            },
            "222333",
            ThreadType::User,
            fixed_ts,
        )
        .unwrap();
        assert_matches_capture(&ctx, &caps, "sendMessage_quote", &spec);

        let spec = build_add_reaction_spec(
            &ctx,
            &Reactions::Heart,
            &ReactionDest {
                msg_id: "1001".to_string(),
                cli_msg_id: "2002".to_string(),
                thread_id: "222333".to_string(),
                thread_type: ThreadType::User,
            },
            fixed_ts,
        )
        .unwrap();
        assert_matches_capture(&ctx, &caps, "addReaction", &spec);

        let spec = build_undo_spec(
            &ctx,
            &UndoOptions {
                msg_id: "1001".to_string(),
                cli_msg_id: "2002".to_string(),
            },
            "222333",
            ThreadType::User,
            fixed_ts,
        )
        .unwrap();
        assert_matches_capture(&ctx, &caps, "undo", &spec);

        let spec = build_send_voice_spec(
            &ctx,
            &SendVoiceOptions {
                voice_url: "https://example.com/v.m4a".to_string(),
                ttl: Some(0),
            },
            0,
            "222333",
            ThreadType::User,
            fixed_ts,
        )
        .unwrap();
        assert_matches_capture(&ctx, &caps, "sendVoice", &spec);

        let spec = build_send_video_spec(
            &ctx,
            &SendVideoOptions {
                video_url: "https://example.com/v.mp4".to_string(),
                thumbnail_url: "https://example.com/t.jpg".to_string(),
                msg: Some("cap".to_string()),
                duration: Some(5000),
                width: Some(640),
                height: Some(480),
                ttl: Some(0),
            },
            0,
            "222333",
            ThreadType::User,
            fixed_ts,
        )
        .unwrap();
        assert_matches_capture(&ctx, &caps, "sendVideo", &spec);

        let spec = build_get_user_info_spec(&ctx, &["555666".to_string()]).unwrap();
        assert_matches_capture(&ctx, &caps, "getUserInfo", &spec);

        let spec = build_get_group_info_spec(&ctx, &["888999".to_string()]).unwrap();
        assert_matches_capture(&ctx, &caps, "getGroupInfo", &spec);

        let spec = build_create_poll_spec(
            &ctx,
            &CreatePollOptions {
                question: "Lunch?".to_string(),
                options: vec!["Pho".to_string(), "Bun".to_string()],
                expired_time: 0,
                allow_multi_choices: false,
                allow_add_new_option: true,
                hide_vote_preview: false,
                is_anonymous: false,
            },
            "888999",
        )
        .unwrap();
        assert_matches_capture(&ctx, &caps, "createPoll", &spec);

        let spec = build_vote_poll_spec(&ctx, 42, &[1, 2]).unwrap();
        assert_matches_capture(&ctx, &caps, "votePoll", &spec);
    }

    #[test]
    fn test_ws_frame_roundtrip() {
        let frame = encode_ws_frame(1, 510, 1, &json!({ "req_id": "req_0" }));
        let (ver, cmd, sub) = parse_ws_header(&frame).unwrap();
        assert_eq!((ver, cmd, sub), (1, 510, 1));
        let body: Value = serde_json::from_slice(&frame[4..]).unwrap();
        assert_eq!(body["req_id"], "req_0");
    }
}
