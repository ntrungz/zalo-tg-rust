use crate::zalo::zca::api::{
    build_get_encrypted_spec, build_post_form_spec, execute_spec, service_url,
};
use crate::zalo::zca::context::ZaloContext;
use crate::zalo::zca::http::RequestSpec;
use crate::zalo::zca::models::ZaloApiError;
use anyhow::Result;
use serde_json::{json, Value};

pub fn build_accept_friend_request_spec(ctx: &ZaloContext, user_id: &str) -> Result<RequestSpec> {
    let base = format!("{}/api/friend/accept", service_url(ctx, "friend")?);
    let params = json!({
        "fid": user_id,
        "language": ctx.language,
    });
    build_post_form_spec(ctx, &base, &[], &params)
}

pub async fn accept_friend_request(ctx: &ZaloContext, user_id: &str) -> Result<Value> {
    let spec = build_accept_friend_request_spec(ctx, user_id)?;
    execute_spec(ctx, &spec).await
}

pub fn build_reject_friend_request_spec(ctx: &ZaloContext, user_id: &str) -> Result<RequestSpec> {
    let base = format!("{}/api/friend/reject", service_url(ctx, "friend")?);
    let params = json!({
        "fid": user_id,
    });
    build_post_form_spec(ctx, &base, &[], &params)
}

pub async fn reject_friend_request(ctx: &ZaloContext, user_id: &str) -> Result<Value> {
    let spec = build_reject_friend_request_spec(ctx, user_id)?;
    execute_spec(ctx, &spec).await
}

pub fn build_undo_friend_request_spec(ctx: &ZaloContext, user_id: &str) -> Result<RequestSpec> {
    let base = format!("{}/api/friend/undo", service_url(ctx, "friend")?);
    let params = json!({
        "fid": user_id,
    });
    build_post_form_spec(ctx, &base, &[], &params)
}

pub async fn undo_friend_request(ctx: &ZaloContext, user_id: &str) -> Result<Value> {
    let spec = build_undo_friend_request_spec(ctx, user_id)?;
    execute_spec(ctx, &spec).await
}

pub fn build_send_friend_request_spec(
    ctx: &ZaloContext,
    msg: &str,
    user_id: &str,
) -> Result<RequestSpec> {
    let base = format!("{}/api/friend/sendreq", service_url(ctx, "friend")?);
    let src_params = json!({ "uidTo": user_id }).to_string();
    let params = json!({
        "toid": user_id,
        "msg": msg,
        "reqsrc": 30,
        "imei": ctx.imei,
        "language": ctx.language,
        "srcParams": src_params,
    });
    build_post_form_spec(ctx, &base, &[], &params)
}

pub async fn send_friend_request(ctx: &ZaloContext, msg: &str, user_id: &str) -> Result<Value> {
    let spec = build_send_friend_request_spec(ctx, msg, user_id)?;
    execute_spec(ctx, &spec).await
}

pub fn build_get_sent_friend_request_spec(ctx: &ZaloContext) -> Result<RequestSpec> {
    let base = format!("{}/api/friend/requested/list", service_url(ctx, "friend")?);
    let params = json!({
        "imei": ctx.imei,
    });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn get_sent_friend_request(ctx: &ZaloContext) -> Result<Value> {
    let spec = build_get_sent_friend_request_spec(ctx)?;
    execute_spec(ctx, &spec).await
}

pub fn build_get_friend_request_status_spec(
    ctx: &ZaloContext,
    user_id: &str,
) -> Result<RequestSpec> {
    let base = format!("{}/api/friend/reqstatus", service_url(ctx, "friend")?);
    let params = json!({
        "fid": user_id,
        "imei": ctx.imei,
    });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn get_friend_request_status(ctx: &ZaloContext, user_id: &str) -> Result<Value> {
    if user_id.is_empty() {
        return Err(ZaloApiError {
            message: "Missing user id".to_string(),
            code: None,
        }
        .into());
    }
    let spec = build_get_friend_request_status_spec(ctx, user_id)?;
    execute_spec(ctx, &spec).await
}

pub fn build_get_friend_recommendations_spec(ctx: &ZaloContext) -> Result<RequestSpec> {
    let base = format!(
        "{}/api/friend/recommendsv2/list",
        service_url(ctx, "friend")?
    );
    let params = json!({
        "imei": ctx.imei,
    });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn get_friend_recommendations(ctx: &ZaloContext) -> Result<Value> {
    let spec = build_get_friend_recommendations_spec(ctx)?;
    execute_spec(ctx, &spec).await
}
