use crate::zalo::zca::context::ZaloContext;
use crate::zalo::zca::crypto::decode_aes;
use crate::zalo::zca::models::ZaloApiError;
use anyhow::{anyhow, bail, Result};
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, COOKIE, LOCATION, ORIGIN,
    REFERER, SET_COOKIE, USER_AGENT,
};
use reqwest::redirect::Policy;
use reqwest::{Body, Method, Response};
use serde_json::Value;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;
use url::Url;

const MAX_REDIRECTS: usize = 10;

#[derive(Debug, Clone)]
pub struct RequestSpec {
    pub method: String,
    pub url: String,
    pub form: Option<Vec<(String, String)>>,
}

pub fn build_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| anyhow!("Failed to build reqwest client: {e}"))
}

pub fn make_url(
    ctx: &ZaloContext,
    base: &str,
    params: &[(&str, String)],
    api_version: bool,
) -> Result<String> {
    let mut url = Url::parse(base)?;
    {
        let mut qp = url.query_pairs_mut();
        for (k, v) in params {
            qp.append_pair(k, v);
        }
    }
    if api_version {
        let has_ver = url.query_pairs().any(|(k, _)| k == "zpw_ver");
        let has_type = url.query_pairs().any(|(k, _)| k == "zpw_type");
        let mut qp = url.query_pairs_mut();
        if !has_ver {
            qp.append_pair("zpw_ver", &ctx.options.api_version.to_string());
        }
        if !has_type {
            qp.append_pair("zpw_type", &ctx.options.api_type.to_string());
        }
    }
    Ok(url.to_string())
}

pub fn get_default_headers(ctx: &ZaloContext, origin: &str) -> Result<HeaderMap> {
    if ctx.user_agent.is_empty() {
        return Err(ZaloApiError {
            message: "User agent is not available".to_string(),
            code: None,
        }
        .into());
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/json, text/plain, */*"),
    );
    headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    let cookie_str = ctx.cookie.get_cookie_string(origin);
    if !cookie_str.is_empty() {
        if let Ok(val) = HeaderValue::from_str(&cookie_str) {
            headers.insert(COOKIE, val);
        }
    }
    headers.insert(ORIGIN, HeaderValue::from_static("https://chat.zalo.me"));
    headers.insert(REFERER, HeaderValue::from_static("https://chat.zalo.me/"));
    headers.insert(
        USER_AGENT,
        HeaderValue::from_str(&ctx.user_agent).map_err(|e| anyhow!("Invalid User-Agent: {e}"))?,
    );
    Ok(headers)
}

fn origin_of(url_str: &str) -> Result<String> {
    let url = Url::parse(url_str)?;
    let scheme = url.scheme();
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("URL missing host: {url_str}"))?;
    match url.port() {
        Some(port) => Ok(format!("{scheme}://{host}:{port}")),
        None => Ok(format!("{scheme}://{host}")),
    }
}

fn save_set_cookies(ctx: &ZaloContext, resp: &Response, origin: &str) {
    for val in resp.headers().get_all(SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            let _ = ctx.cookie.set_cookie_from_header(s, origin);
        }
    }
}

pub async fn request(
    ctx: &ZaloContext,
    url: &str,
    method: Method,
    headers: Option<HeaderMap>,
    body: Option<Body>,
    raw: bool,
) -> Result<Response> {
    let mut current_url = url.to_string();
    let mut current_method = method;
    let mut current_body = body;
    let mut custom_headers = headers;

    for hop in 0..=MAX_REDIRECTS {
        let origin = origin_of(&current_url)?;
        let mut req_headers = if raw {
            custom_headers.clone().unwrap_or_default()
        } else {
            let mut defaults = get_default_headers(ctx, &origin)?;
            if let Some(ref extra) = custom_headers {
                for (k, v) in extra.iter() {
                    defaults.insert(k.clone(), v.clone());
                }
            }
            // Refresh Cookie header for this hop's origin
            let cookie_str = ctx.cookie.get_cookie_string(&origin);
            if !cookie_str.is_empty() {
                if let Ok(val) = HeaderValue::from_str(&cookie_str) {
                    defaults.insert(COOKIE, val);
                }
            }
            defaults
        };

        if hop > 0 && !raw {
            req_headers.insert(REFERER, HeaderValue::from_static("https://id.zalo.me/"));
        }

        let mut builder = ctx
            .http_client
            .request(current_method.clone(), &current_url);
        builder = builder.headers(req_headers);
        if let Some(b) = current_body.take() {
            builder = builder.body(b);
        }

        let resp = builder.send().await?;

        if !raw {
            save_set_cookies(ctx, &resp, &origin);
        }

        if let Some(loc_val) = resp.headers().get(LOCATION) {
            if hop == MAX_REDIRECTS {
                bail!("Too many redirects (> {MAX_REDIRECTS}) at {current_url}");
            }
            let loc_str = loc_val.to_str()?;
            let next_url = Url::parse(&current_url)?.join(loc_str)?.to_string();
            current_url = next_url;
            current_method = Method::GET;
            current_body = None;
            if let Some(ref mut ch) = custom_headers {
                ch.insert(REFERER, HeaderValue::from_static("https://id.zalo.me/"));
            }
            continue;
        }

        return Ok(resp);
    }

    unreachable!()
}

pub async fn request_multipart(
    ctx: &ZaloContext,
    url: &str,
    form: reqwest::multipart::Form,
    extra_headers: Option<HeaderMap>,
) -> Result<Response> {
    let origin = origin_of(url)?;
    let mut headers = get_default_headers(ctx, &origin)?;
    // Let reqwest set multipart/form-data boundary Content-Type
    headers.remove(CONTENT_TYPE);
    if let Some(extra) = extra_headers {
        for (k, v) in extra.iter() {
            headers.insert(k.clone(), v.clone());
        }
    }
    let resp = ctx
        .http_client
        .post(url)
        .headers(headers)
        .multipart(form)
        .send()
        .await?;
    save_set_cookies(ctx, &resp, &origin);
    Ok(resp)
}

pub fn encode_form_body(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs.iter().copied())
        .finish()
}

pub async fn resolve_response(
    ctx: &ZaloContext,
    resp: Response,
    is_encrypted: bool,
) -> Result<Value> {
    let status = resp.status();
    if !status.is_success() {
        return Err(ZaloApiError {
            message: format!("Request failed with status code {}", status.as_u16()),
            code: None,
        }
        .into());
    }

    let json_data: Value = resp.json().await.map_err(|e| ZaloApiError {
        message: format!("Failed to parse response data: {e}"),
        code: None,
    })?;

    let outer_code = json_data
        .get("error_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if outer_code != 0 {
        let msg = json_data
            .get("error_message")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown Zalo error")
            .to_string();
        return Err(ZaloApiError {
            message: msg,
            code: Some(outer_code),
        }
        .into());
    }

    let decoded_data: Value = if is_encrypted {
        let enc_str = json_data
            .get("data")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ZaloApiError {
                message: "Failed to parse response data: missing encrypted data string".to_string(),
                code: None,
            })?;
        let decrypted = decode_aes(&ctx.secret_key, enc_str).map_err(|e| ZaloApiError {
            message: format!("Failed to decrypt response data: {e}"),
            code: None,
        })?;
        serde_json::from_str(&decrypted).map_err(|e| ZaloApiError {
            message: format!("Failed to parse decrypted JSON: {e}"),
            code: None,
        })?
    } else {
        json_data
    };

    let inner_code = decoded_data
        .get("error_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if inner_code != 0 {
        let msg = decoded_data
            .get("error_message")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown Zalo error")
            .to_string();
        return Err(ZaloApiError {
            message: msg,
            code: Some(inner_code),
        }
        .into());
    }

    Ok(decoded_data.get("data").cloned().unwrap_or(Value::Null))
}
