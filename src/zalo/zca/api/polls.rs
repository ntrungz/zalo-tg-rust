use crate::zalo::zca::api::{
    build_get_encrypted_spec, build_post_form_spec, execute_spec, service_url,
};
use crate::zalo::zca::context::ZaloContext;
use crate::zalo::zca::http::RequestSpec;
use crate::zalo::zca::models::{CreatePollOptions, ZaloApiError};
use anyhow::Result;
use serde_json::{json, Value};

pub fn build_create_poll_spec(
    ctx: &ZaloContext,
    options: &CreatePollOptions,
    group_id: &str,
) -> Result<RequestSpec> {
    let base = format!("{}/api/poll/create", service_url(ctx, "group")?);
    let params = json!({
        "group_id": group_id,
        "question": options.question,
        "options": options.options,
        "expired_time": options.expired_time,
        "pinAct": false,
        "allow_multi_choices": options.allow_multi_choices,
        "allow_add_new_option": options.allow_add_new_option,
        "is_hide_vote_preview": options.hide_vote_preview,
        "is_anonymous": options.is_anonymous,
        "poll_type": 0,
        "src": 1,
        "imei": ctx.imei,
    });
    build_post_form_spec(ctx, &base, &[], &params)
}

pub async fn create_poll(
    ctx: &ZaloContext,
    options: CreatePollOptions,
    group_id: &str,
) -> Result<Value> {
    let spec = build_create_poll_spec(ctx, &options, group_id)?;
    execute_spec(ctx, &spec).await
}

pub fn build_get_poll_detail_spec(ctx: &ZaloContext, poll_id: i64) -> Result<RequestSpec> {
    let base = format!("{}/api/poll/detail", service_url(ctx, "group")?);
    let params = json!({
        "poll_id": poll_id,
        "imei": ctx.imei,
    });
    build_post_form_spec(ctx, &base, &[], &params)
}

pub async fn get_poll_detail(ctx: &ZaloContext, poll_id: i64) -> Result<Value> {
    if poll_id == 0 {
        return Err(ZaloApiError {
            message: "Missing poll id".to_string(),
            code: None,
        }
        .into());
    }
    let spec = build_get_poll_detail_spec(ctx, poll_id)?;
    execute_spec(ctx, &spec).await
}

pub fn build_vote_poll_spec(
    ctx: &ZaloContext,
    poll_id: i64,
    option_ids: &[i64],
) -> Result<RequestSpec> {
    let base = format!("{}/api/poll/vote", service_url(ctx, "group")?);
    let params = json!({
        "poll_id": poll_id,
        "option_ids": option_ids,
        "imei": ctx.imei,
    });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn vote_poll(ctx: &ZaloContext, poll_id: i64, option_ids: Vec<i64>) -> Result<Value> {
    let spec = build_vote_poll_spec(ctx, poll_id, &option_ids)?;
    execute_spec(ctx, &spec).await
}

pub fn build_lock_poll_spec(ctx: &ZaloContext, poll_id: i64) -> Result<RequestSpec> {
    let base = format!("{}/api/poll/end", service_url(ctx, "group")?);
    let params = json!({
        "poll_id": poll_id,
        "imei": ctx.imei,
    });
    build_post_form_spec(ctx, &base, &[], &params)
}

pub async fn lock_poll(ctx: &ZaloContext, poll_id: i64) -> Result<Value> {
    let spec = build_lock_poll_spec(ctx, poll_id)?;
    execute_spec(ctx, &spec).await
}
