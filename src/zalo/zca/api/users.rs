use crate::zalo::zca::api::{
    build_get_encrypted_spec, build_post_form_spec, execute_spec, service_url,
};
use crate::zalo::zca::context::ZaloContext;
use crate::zalo::zca::http::{make_url, request, resolve_response, RequestSpec};
use crate::zalo::zca::models::ZaloApiError;
use anyhow::Result;
use reqwest::Method;
use serde_json::{json, Value};

const AVATAR_SIZE_SMALL: u32 = 120;
const AVATAR_SIZE_LARGE: u32 = 240;

pub fn build_get_user_info_spec(ctx: &ZaloContext, user_ids: &[String]) -> Result<RequestSpec> {
    if user_ids.is_empty() {
        return Err(ZaloApiError {
            message: "Missing user id".to_string(),
            code: None,
        }
        .into());
    }
    let mapped: Vec<String> = user_ids
        .iter()
        .map(|id| {
            if id.contains('_') {
                id.clone()
            } else {
                format!("{id}_0")
            }
        })
        .collect();
    let base = format!(
        "{}/api/social/friend/getprofiles/v2",
        service_url(ctx, "profile")?
    );
    let phonebook = ctx
        .extra_ver
        .get("phonebook")
        .cloned()
        .unwrap_or(Value::Null);
    let params = json!({
        "phonebook_version": phonebook,
        "friend_pversion_map": mapped,
        "avatar_size": AVATAR_SIZE_SMALL,
        "language": ctx.language,
        "show_online_status": 1,
        "imei": ctx.imei,
    });
    build_post_form_spec(ctx, &base, &[], &params)
}

pub async fn get_user_info(ctx: &ZaloContext, user_ids: &[String]) -> Result<Value> {
    let spec = build_get_user_info_spec(ctx, user_ids)?;
    execute_spec(ctx, &spec).await
}

pub fn build_get_all_friends_spec(
    ctx: &ZaloContext,
    count: Option<u32>,
    page: Option<u32>,
) -> Result<RequestSpec> {
    let base = format!(
        "{}/api/social/friend/getfriends",
        service_url(ctx, "profile")?
    );
    let params = json!({
        "incInvalid": 1,
        "page": page.unwrap_or(1),
        "count": count.unwrap_or(20000),
        "avatar_size": AVATAR_SIZE_SMALL,
        "actiontime": 0,
        "imei": ctx.imei,
    });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn get_all_friends(
    ctx: &ZaloContext,
    count: Option<u32>,
    page: Option<u32>,
) -> Result<Value> {
    let spec = build_get_all_friends_spec(ctx, count, page)?;
    execute_spec(ctx, &spec).await
}

pub fn build_get_alias_list_spec(
    ctx: &ZaloContext,
    count: Option<u32>,
    page: Option<u32>,
) -> Result<RequestSpec> {
    let base = format!("{}/api/alias/list", service_url(ctx, "alias")?);
    let params = json!({
        "page": page.unwrap_or(1),
        "count": count.unwrap_or(100),
        "imei": ctx.imei,
    });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn get_alias_list(
    ctx: &ZaloContext,
    count: Option<u32>,
    page: Option<u32>,
) -> Result<Value> {
    let spec = build_get_alias_list_spec(ctx, count, page)?;
    execute_spec(ctx, &spec).await
}

pub fn build_find_user_spec(ctx: &ZaloContext, phone_number: &str) -> Result<RequestSpec> {
    if phone_number.is_empty() {
        return Err(ZaloApiError {
            message: "Missing phoneNumber".to_string(),
            code: None,
        }
        .into());
    }
    let normalized = if phone_number.starts_with('0') && ctx.language == "vi" {
        format!("84{}", &phone_number[1..])
    } else {
        phone_number.to_string()
    };
    let base = format!("{}/api/friend/profile/get", service_url(ctx, "friend")?);
    let params = json!({
        "phone": normalized,
        "avatar_size": AVATAR_SIZE_LARGE,
        "language": ctx.language,
        "imei": ctx.imei,
        "reqSrc": 40,
    });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn find_user(ctx: &ZaloContext, phone_number: &str) -> Result<Value> {
    let spec = build_find_user_spec(ctx, phone_number)?;
    match execute_spec(ctx, &spec).await {
        Ok(v) => Ok(v),
        Err(e) => {
            if let Some(zerr) = e.downcast_ref::<ZaloApiError>() {
                if zerr.code == Some(216) {
                    return Ok(Value::Null);
                }
            }
            Err(e)
        }
    }
}

pub fn build_find_user_by_username_spec(ctx: &ZaloContext, username: &str) -> Result<RequestSpec> {
    let base = format!(
        "{}/api/friend/search/by-user-name",
        service_url(ctx, "friend")?
    );
    let params = json!({
        "user_name": username,
        "avatar_size": AVATAR_SIZE_LARGE,
    });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn find_user_by_username(ctx: &ZaloContext, username: &str) -> Result<Value> {
    let spec = build_find_user_by_username_spec(ctx, username)?;
    execute_spec(ctx, &spec).await
}

pub fn build_fetch_account_info_spec(ctx: &ZaloContext) -> Result<RequestSpec> {
    let base = format!("{}/api/social/profile/me-v2", service_url(ctx, "profile")?);
    let url = make_url(ctx, &base, &[], true)?;
    Ok(RequestSpec {
        method: "GET".to_string(),
        url,
        form: None,
    })
}

pub async fn fetch_account_info(ctx: &ZaloContext) -> Result<Value> {
    let spec = build_fetch_account_info_spec(ctx)?;
    let resp = request(ctx, &spec.url, Method::GET, None, None, false).await?;
    resolve_response(ctx, resp, true).await
}

pub fn build_get_mute_spec(ctx: &ZaloContext) -> Result<RequestSpec> {
    let base = format!(
        "{}/api/social/profile/getmute",
        service_url(ctx, "profile")?
    );
    let params = json!({ "imei": ctx.imei });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn get_mute(ctx: &ZaloContext) -> Result<Value> {
    let spec = build_get_mute_spec(ctx)?;
    execute_spec(ctx, &spec).await
}
