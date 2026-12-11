use crate::config;
use crate::util::private_file::write_private_json_file;
use crate::util::shared_temp::{create_shared_temp_path, prepare_shared_temp_file};
use crate::zalo::app_api::{invalidate_app_session, AppCookie, AppSession, PC_UA};
use crate::zalo::client::QRLoginHooks;
use crate::zalo::zca::context::ZaloOptions;
use crate::zalo::zca::models::Credentials;
use crate::zalo::zca::{Zalo, ZaloApi};
use anyhow::{anyhow, bail, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use chrono::Utc;
use image::{imageops::FilterType, DynamicImage, Luma};
use md5::{Digest, Md5};
use qrcode::QrCode;
use reqwest::redirect::Policy;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

const AUTH_DOMAIN: &str = "https://wpa.zaloapp.com";
const API_TYPE: u32 = 30;
const API_VERSION: u32 = 671;

pub type AppLoginHooks = QRLoginHooks;

static ACTIVE_APP_CANCEL: Mutex<Option<CancellationToken>> = Mutex::new(None);

pub fn cancel_active_app_login() -> bool {
    let mut guard = ACTIVE_APP_CANCEL.lock().unwrap();
    if let Some(tok) = guard.take() {
        tok.cancel();
        true
    } else {
        false
    }
}

fn md5_hex(input: &[u8]) -> String {
    let mut hasher = Md5::new();
    hasher.update(input);
    hex::encode(hasher.finalize())
}

fn sign_key(endpoint_name: &str, params: &[(String, String)]) -> String {
    let mut sorted: Vec<(&str, &str)> = params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let mut seed = format!("zsecure{endpoint_name}");
    for (_, v) in sorted {
        seed.push_str(v);
    }
    md5_hex(seed.as_bytes())
}

fn auth_params(body: &[(&str, String)], endpoint: &str) -> Vec<(String, String)> {
    let mut params: Vec<(String, String)> = body
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect();
    params.push(("type".to_string(), API_TYPE.to_string()));
    params.push(("client_version".to_string(), API_VERSION.to_string()));
    let sk = sign_key(endpoint, &params);
    params.push(("signkey".to_string(), sk));
    params
}

#[derive(Debug, Clone)]
struct JarCookie {
    name: String,
    value: String,
    domain: String,
    path: String,
    secure: bool,
    http_only: bool,
    max_age: Option<i64>,
    same_site: String,
    creation: String,
    last_accessed: String,
}

#[derive(Default)]
struct AppCookieJar {
    store: HashMap<String, JarCookie>,
}

impl AppCookieJar {
    fn ingest_headers(&mut self, headers: &reqwest::header::HeaderMap, origin_url: &str) {
        let origin_host = Url::parse(origin_url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_string()))
            .unwrap_or_default();

        for val in headers.get_all(reqwest::header::SET_COOKIE) {
            let Ok(raw) = val.to_str() else {
                continue;
            };
            let parts: Vec<&str> = raw.split(';').map(|s| s.trim()).collect();
            let Some(first) = parts.first() else {
                continue;
            };
            let Some(eq_idx) = first.find('=') else {
                continue;
            };
            let name = first[..eq_idx].trim().to_string();
            let value = first[eq_idx + 1..].trim().to_string();
            let mut domain = origin_host.clone();
            let mut cook_path = "/".to_string();
            let mut secure = false;
            let mut http_only = false;
            let mut max_age: Option<i64> = None;
            let mut same_site = "lax".to_string();

            for attr in parts.iter().skip(1) {
                let lower = attr.to_ascii_lowercase();
                if lower.starts_with("domain=") {
                    domain = attr[7..].trim().trim_start_matches('.').to_string();
                } else if lower.starts_with("path=") {
                    cook_path = attr[5..].trim().to_string();
                } else if lower.starts_with("max-age=") {
                    if let Ok(n) = attr[8..].trim().parse::<i64>() {
                        if n != 0 {
                            max_age = Some(n);
                        }
                    }
                } else if lower.starts_with("samesite=") {
                    same_site = attr[9..].trim().to_ascii_lowercase();
                } else if lower == "secure" {
                    secure = true;
                } else if lower == "httponly" {
                    http_only = true;
                }
            }

            let now = Utc::now().to_rfc3339();
            let key = format!("{domain}::{name}");
            self.store.insert(
                key,
                JarCookie {
                    name,
                    value,
                    domain,
                    path: cook_path,
                    secure,
                    http_only,
                    max_age,
                    same_site,
                    creation: now.clone(),
                    last_accessed: now,
                },
            );
        }
    }

    fn header_for(&self, url_str: &str) -> String {
        let Ok(parsed) = Url::parse(url_str) else {
            return String::new();
        };
        let host = parsed.host_str().unwrap_or("");
        let is_secure = parsed.scheme() == "https";
        let mut parts = Vec::new();
        for c in self.store.values() {
            if !host.ends_with(&c.domain) && host != c.domain {
                continue;
            }
            if c.secure && !is_secure {
                continue;
            }
            parts.push(format!("{}={}", c.name, c.value));
        }
        parts.join("; ")
    }

    fn to_zca_format(&self) -> Vec<Value> {
        self.store
            .values()
            .map(|c| {
                let mapped_domain = if c.domain.contains("zaloapp.com") {
                    "chat.zalo.me"
                } else {
                    c.domain.as_str()
                };
                let mut map = Map::new();
                map.insert("key".into(), Value::String(c.name.clone()));
                map.insert("value".into(), Value::String(c.value.clone()));
                map.insert("domain".into(), Value::String(mapped_domain.to_string()));
                map.insert("path".into(), Value::String(c.path.clone()));
                map.insert("secure".into(), Value::Bool(c.secure));
                map.insert("httpOnly".into(), Value::Bool(c.http_only));
                map.insert("hostOnly".into(), Value::Bool(false));
                map.insert("creation".into(), Value::String(c.creation.clone()));
                map.insert(
                    "lastAccessed".into(),
                    Value::String(c.last_accessed.clone()),
                );
                if let Some(ma) = c.max_age {
                    map.insert("maxAge".into(), json!(ma));
                }
                map.insert("sameSite".into(), Value::String(c.same_site.clone()));
                Value::Object(map)
            })
            .collect()
    }

    fn to_raw_pairs(&self) -> Vec<AppCookie> {
        self.store
            .values()
            .map(|c| AppCookie {
                name: c.name.clone(),
                value: c.value.clone(),
                domain: c.domain.clone(),
            })
            .collect()
    }

    fn len(&self) -> usize {
        self.store.len()
    }
}

async fn get_with_session(
    client: &reqwest::Client,
    jar: &Mutex<AppCookieJar>,
    initial_url: &str,
    timeout: Duration,
) -> Result<reqwest::Response> {
    let mut current_url = initial_url.to_string();
    for _ in 0..=5 {
        let cookie_hdr = jar.lock().unwrap().header_for(&current_url);
        let mut req = client
            .get(&current_url)
            .timeout(timeout)
            .header("User-Agent", PC_UA)
            .header("Accept", "application/json");
        if !cookie_hdr.is_empty() {
            req = req.header("Cookie", cookie_hdr);
        }
        let resp = req.send().await?;
        jar.lock()
            .unwrap()
            .ingest_headers(resp.headers(), &current_url);

        if resp.status().is_redirection() {
            if let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            {
                let next = Url::parse(&current_url)?.join(loc)?.to_string();
                current_url = next;
                continue;
            }
        }
        return Ok(resp);
    }
    bail!("Too many redirects")
}

pub(crate) fn render_qr_png(text: &str, size_px: u32) -> Result<Vec<u8>> {
    let code = QrCode::new(text.as_bytes())?;
    let img = code
        .render::<Luma<u8>>()
        .quiet_zone(true)
        .min_dimensions(size_px, size_px)
        .build();
    let dyn_img = DynamicImage::ImageLuma8(img).resize_exact(size_px, size_px, FilterType::Nearest);
    let mut buf = std::io::Cursor::new(Vec::new());
    dyn_img.write_to(&mut buf, image::ImageFormat::Png)?;
    Ok(buf.into_inner())
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ZaloPCClient".to_string())
}

fn extract_display_name(login_data: &Value, uid: &str) -> String {
    for key in ["send2me_name", "name", "zaloName"] {
        if let Some(val) = login_data.get(key) {
            if let Some(s) = val.as_str() {
                if !s.trim().is_empty() {
                    return s.to_string();
                }
            } else if let Some(obj) = val.as_object() {
                if let Some(vi) = obj.get("VI").and_then(|v| v.as_str()) {
                    return vi.to_string();
                }
                if let Some(en) = obj.get("EN").and_then(|v| v.as_str()) {
                    return en.to_string();
                }
            }
        }
    }
    uid.to_string()
}

pub async fn trigger_app_login(hooks: AppLoginHooks) -> Result<Arc<ZaloApi>> {
    let cancel = CancellationToken::new();
    {
        let mut guard = ACTIVE_APP_CANCEL.lock().unwrap();
        if let Some(prev) = guard.replace(cancel.clone()) {
            prev.cancel();
        }
    }

    struct ActiveGuard;
    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            *ACTIVE_APP_CANCEL.lock().unwrap() = None;
        }
    }
    let _guard = ActiveGuard;

    let ensure_active = || -> Result<()> {
        if cancel.is_cancelled() {
            bail!("App QR login cancelled");
        }
        Ok(())
    };

    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(20))
        .build()?;
    let jar = Arc::new(Mutex::new(AppCookieJar::default()));
    let imei = format!("{}-{}", Uuid::new_v4(), md5_hex(PC_UA.as_bytes()));
    let host = hostname();

    // ── Step 1: Request QR ────────────────────────────────────────────────────
    println!("[AppLogin] Requesting QR from Zalo PC API...");
    let req_params = auth_params(
        &[
            ("language", "vi".to_string()),
            ("client_time", Utc::now().timestamp().to_string()),
            ("imei", imei.clone()),
            ("computer_name", host.clone()),
            ("logged_uids", "[]".to_string()),
        ],
        "reqqr",
    );
    let mut r1_url = Url::parse(&format!("{AUTH_DOMAIN}/api/login/reqqr"))?;
    {
        let mut qp = r1_url.query_pairs_mut();
        for (k, v) in &req_params {
            qp.append_pair(k, v);
        }
    }
    let r1_url_str = r1_url.to_string();

    let r1_res = client
        .get(&r1_url_str)
        .timeout(Duration::from_secs(15))
        .header("User-Agent", PC_UA)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| anyhow!("[AppLogin] reqqr network error: {e}"))?;

    if !r1_res.status().is_success() {
        bail!("[AppLogin] reqqr network error: HTTP {}", r1_res.status());
    }
    let r1_body: Value = r1_res
        .json()
        .await
        .map_err(|e| anyhow!("[AppLogin] reqqr parse error: {e}"))?;

    let err_code = r1_body
        .get("error_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(-1);
    if err_code != 0 {
        let msg = r1_body
            .get("error_message")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| r1_body.to_string());
        bail!("[AppLogin] reqqr failed [{err_code}]: {msg}");
    }

    let inner = r1_body.get("data").cloned().unwrap_or(Value::Null);
    let base64_qr = inner
        .get("base64_qr")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let token_id = inner
        .get("token_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let poll_url = inner
        .get("chk_wait_cfirm")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    if base64_qr.is_empty() && token_id.is_empty() {
        bail!("[AppLogin] No QR data in reqqr response: {inner}");
    }

    let qr_img_path = create_shared_temp_path("zalo-tg-app", "zalo-app-qr", ".png");
    if let Some(parent) = qr_img_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if !base64_qr.is_empty() {
        let raw_b64 = base64_qr.split(',').last().unwrap_or(&base64_qr).trim();
        let bytes = B64.decode(raw_b64)?;
        fs::write(&qr_img_path, bytes)?;
    } else {
        let png = render_qr_png(&token_id, 400)?;
        fs::write(&qr_img_path, png)?;
    }
    prepare_shared_temp_file(&qr_img_path);

    if let Some(cb) = &hooks.on_qr_ready {
        cb(qr_img_path.clone(), token_id.clone()).await?;
    }
    ensure_active()?;

    if poll_url.is_empty() {
        bail!("[AppLogin] No poll URL returned from reqqr");
    }

    // ── Step 2: Poll for scan ─────────────────────────────────────────────────
    println!("[AppLogin] Polling for QR scan...");
    let mut confirmed = false;
    for _ in 0..90 {
        tokio::select! {
            _ = cancel.cancelled() => bail!("App QR login cancelled"),
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
        ensure_active()?;
        let poll_fut = get_with_session(&client, &jar, &poll_url, Duration::from_secs(10));
        let poll_res = tokio::select! {
            _ = cancel.cancelled() => bail!("App QR login cancelled"),
            r = poll_fut => r,
        };
        if let Ok(resp) = poll_res {
            if let Ok(val) = resp.json::<Value>().await {
                let ec = val
                    .get("error_code")
                    .or_else(|| val.get("errorCode"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(-1);
                if ec == 0 {
                    confirmed = true;
                    break;
                }
            }
        }
    }

    if !confirmed {
        bail!("[AppLogin] QR timeout: not scanned within 3 minutes");
    }
    if let Some(cb) = &hooks.on_scanned {
        cb("Zalo".to_string()).await;
    }

    // ── Step 3: getLoginInfo ──────────────────────────────────────────────────
    println!("[AppLogin] Getting login info...");
    let info_params = auth_params(
        &[
            ("imei", imei.clone()),
            ("computer_name", host),
            ("language", "vi".to_string()),
            ("ts", Utc::now().timestamp_millis().to_string()),
        ],
        "getlogininfo",
    );
    let mut info_url = Url::parse(&format!("{AUTH_DOMAIN}/api/login/getLoginInfo"))?;
    {
        let mut qp = info_url.query_pairs_mut();
        for (k, v) in &info_params {
            qp.append_pair(k, v);
        }
    }
    let info_resp =
        get_with_session(&client, &jar, info_url.as_str(), Duration::from_secs(20)).await?;
    let r4: Value = info_resp.json().await?;
    let r4_code = r4.get("error_code").and_then(|v| v.as_i64()).unwrap_or(-1);
    if r4_code != 0 {
        let msg = r4
            .get("error_message")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| r4.to_string());
        bail!("[AppLogin] getLoginInfo failed [{r4_code}]: {msg}");
    }

    let login_data = r4.get("data").cloned().unwrap_or_else(|| json!({}));
    let uid = login_data
        .get("uid")
        .and_then(|v| {
            v.as_str()
                .map(|s| s.to_string())
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default();
    let display_name = extract_display_name(&login_data, &uid);

    let (zca_cookies, raw_cookies, jar_len) = {
        let guard = jar.lock().unwrap();
        (guard.to_zca_format(), guard.to_raw_pairs(), guard.len())
    };
    println!("[AppLogin] Got credentials for {display_name} (uid={uid}), cookies: {jar_len}");

    // ── Step 4: Save credentials & app-session, hydrate Zalo ──────────────────
    let credentials_path = &config::get().zalo.credentials_path;
    let credentials_json = json!({
        "imei": imei,
        "cookie": zca_cookies,
        "userAgent": PC_UA,
    });
    write_private_json_file(credentials_path, &credentials_json)?;
    println!(
        "[AppLogin] Credentials saved → {}",
        credentials_path.display()
    );

    let zpw_enk = login_data
        .get("zpw_enk")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let dkey = login_data
        .get("dkey")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    if !zpw_enk.is_empty() {
        let app_session_path = credentials_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("app-session.json");
        let app_session = AppSession {
            zpw_enk,
            dkey,
            imei: imei.clone(),
            cookies: raw_cookies,
        };
        write_private_json_file(&app_session_path, &app_session)?;
        invalidate_app_session();
        println!(
            "[AppLogin] App session saved → {}",
            app_session_path.display()
        );
    }

    let credentials = Credentials {
        imei,
        cookie: Value::Array(zca_cookies),
        user_agent: PC_UA.to_string(),
        language: Some("vi".to_string()),
    };

    let zalo = Zalo::new(ZaloOptions::default());
    let api = zalo.login(credentials).await?;
    println!("[AppLogin] zca login successful ✓");
    if let Some(cb) = &hooks.on_success {
        cb().await;
    }
    Ok(api)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_key_sorts_alphabetically() {
        let params = vec![
            ("b".to_string(), "2".to_string()),
            ("a".to_string(), "1".to_string()),
        ];
        // seed = "zsecuretest12"
        let expected = md5_hex(b"zsecuretest12");
        assert_eq!(sign_key("test", &params), expected);
    }

    #[test]
    fn cookie_jar_remaps_zaloapp_domain_for_zca() {
        let mut jar = AppCookieJar::default();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.append(
            reqwest::header::SET_COOKIE,
            "zpw_sek=secret123; Domain=.zaloapp.com; Path=/; HttpOnly; Secure"
                .parse()
                .unwrap(),
        );
        jar.ingest_headers(&headers, "https://wpa.zaloapp.com/api/login/reqqr");

        let zca = jar.to_zca_format();
        assert_eq!(zca.len(), 1);
        assert_eq!(zca[0]["domain"], "chat.zalo.me");
        assert_eq!(zca[0]["key"], "zpw_sek");
        assert_eq!(zca[0]["value"], "secret123");

        let raw = jar.to_raw_pairs();
        assert_eq!(raw[0].domain, "zaloapp.com");
    }

    #[test]
    fn renders_valid_png_qr() {
        let png = render_qr_png("hello-zalo", 300).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}
