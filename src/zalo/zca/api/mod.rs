pub mod attachments;
pub mod friends;
pub mod groups;
pub mod messages;
pub mod polls;
pub mod stickers;
pub mod users;

use crate::zalo::zca::context::ZaloContext;
use crate::zalo::zca::crypto::encode_aes;
use crate::zalo::zca::http::{encode_form_body, make_url, request, resolve_response, RequestSpec};
use crate::zalo::zca::models::ZaloApiError;
use anyhow::Result;
use reqwest::{Body, Method};
use serde_json::Value;

pub(crate) fn service_url(ctx: &ZaloContext, key: &str) -> Result<String> {
    let val = ctx.zpw_service_map.get(key);
    let url = val
        .and_then(|v| {
            if let Some(arr) = v.as_array() {
                arr.first().and_then(|x| x.as_str())
            } else {
                v.as_str()
            }
        })
        .ok_or_else(|| ZaloApiError {
            message: format!("Missing service URL for '{key}'"),
            code: None,
        })?;
    Ok(url.to_string())
}

pub(crate) fn encrypt_params(ctx: &ZaloContext, params: &Value) -> Result<String> {
    encode_aes(&ctx.secret_key, &params.to_string()).map_err(|e| {
        ZaloApiError {
            message: format!("Failed to encrypt params: {e}"),
            code: None,
        }
        .into()
    })
}

pub(crate) fn build_post_form_spec(
    ctx: &ZaloContext,
    base_url: &str,
    query: &[(&str, String)],
    params: &Value,
) -> Result<RequestSpec> {
    let encrypted = encrypt_params(ctx, params)?;
    let url = make_url(ctx, base_url, query, true)?;
    Ok(RequestSpec {
        method: "POST".to_string(),
        url,
        form: Some(vec![("params".to_string(), encrypted)]),
    })
}

pub(crate) fn build_get_encrypted_spec(
    ctx: &ZaloContext,
    base_url: &str,
    params: &Value,
) -> Result<RequestSpec> {
    let encrypted = encrypt_params(ctx, params)?;
    let service_url = make_url(ctx, base_url, &[], true)?;
    let url = make_url(ctx, &service_url, &[("params", encrypted)], true)?;
    Ok(RequestSpec {
        method: "GET".to_string(),
        url,
        form: None,
    })
}

pub(crate) async fn execute_spec(ctx: &ZaloContext, spec: &RequestSpec) -> Result<Value> {
    let method = if spec.method == "POST" {
        Method::POST
    } else {
        Method::GET
    };
    let body = spec.form.as_ref().map(|pairs| {
        let refs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        Body::from(encode_form_body(&refs))
    });
    let resp = request(ctx, &spec.url, method, None, body, false).await?;
    resolve_response(ctx, resp, true).await
}
