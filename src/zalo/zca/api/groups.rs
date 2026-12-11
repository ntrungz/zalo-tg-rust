use crate::zalo::zca::api::{
    build_get_encrypted_spec, build_post_form_spec, execute_spec, service_url,
};
use crate::zalo::zca::context::ZaloContext;
use crate::zalo::zca::http::{make_url, request, resolve_response, RequestSpec};
use crate::zalo::zca::models::{
    GroupInviteBoxListParams, ReviewPendingMemberOptions, ZaloApiError,
};
use anyhow::Result;
use reqwest::Method;
use serde_json::{json, Map, Value};

pub fn build_get_group_info_spec(ctx: &ZaloContext, group_ids: &[String]) -> Result<RequestSpec> {
    let base = format!("{}/api/group/getmg-v2", service_url(ctx, "group")?);
    let mut map = Map::new();
    for id in group_ids {
        map.insert(id.clone(), json!(0));
    }
    let params = json!({
        "gridVerMap": Value::Object(map).to_string(),
    });
    build_post_form_spec(ctx, &base, &[], &params)
}

pub async fn get_group_info(ctx: &ZaloContext, group_ids: &[String]) -> Result<Value> {
    let spec = build_get_group_info_spec(ctx, group_ids)?;
    execute_spec(ctx, &spec).await
}

pub fn build_get_all_groups_spec(ctx: &ZaloContext) -> Result<RequestSpec> {
    let base = format!("{}/api/group/getlg/v4", service_url(ctx, "group_poll")?);
    let url = make_url(ctx, &base, &[], true)?;
    Ok(RequestSpec {
        method: "GET".to_string(),
        url,
        form: None,
    })
}

pub async fn get_all_groups(ctx: &ZaloContext) -> Result<Value> {
    let spec = build_get_all_groups_spec(ctx)?;
    let resp = request(ctx, &spec.url, Method::GET, None, None, false).await?;
    resolve_response(ctx, resp, true).await
}

pub fn build_leave_group_spec(
    ctx: &ZaloContext,
    group_id: &str,
    silent: Option<bool>,
) -> Result<RequestSpec> {
    let base = format!("{}/api/group/leave", service_url(ctx, "group")?);
    let params = json!({
        "grids": [group_id],
        "imei": ctx.imei,
        "silent": if silent.unwrap_or(false) { 1 } else { 0 },
        "language": ctx.language,
    });
    build_post_form_spec(ctx, &base, &[], &params)
}

pub async fn leave_group(ctx: &ZaloContext, group_id: &str, silent: Option<bool>) -> Result<Value> {
    let spec = build_leave_group_spec(ctx, group_id, silent)?;
    execute_spec(ctx, &spec).await
}

pub fn build_join_group_link_spec(ctx: &ZaloContext, link: &str) -> Result<RequestSpec> {
    let base = format!("{}/api/group/link/join", service_url(ctx, "group")?);
    let params = json!({
        "link": link,
        "clientLang": ctx.language,
    });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn join_group_link(ctx: &ZaloContext, link: &str) -> Result<Value> {
    let spec = build_join_group_link_spec(ctx, link)?;
    execute_spec(ctx, &spec).await
}

pub fn build_join_group_invite_box_spec(ctx: &ZaloContext, group_id: &str) -> Result<RequestSpec> {
    let base = format!("{}/api/group/inv-box/join", service_url(ctx, "group")?);
    let params = json!({
        "grid": group_id,
        "lang": ctx.language,
    });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn join_group_invite_box(ctx: &ZaloContext, group_id: &str) -> Result<Value> {
    let spec = build_join_group_invite_box_spec(ctx, group_id)?;
    execute_spec(ctx, &spec).await
}

pub fn build_get_group_link_info_spec(ctx: &ZaloContext, link: &str) -> Result<RequestSpec> {
    let base = format!("{}/api/group/link/ginfo", service_url(ctx, "group")?);
    let params = json!({
        "link": link,
        "avatar_size": 120,
        "member_avatar_size": 120,
        "mpage": 1,
    });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn get_group_link_info(ctx: &ZaloContext, link: &str) -> Result<Value> {
    let spec = build_get_group_link_info_spec(ctx, link)?;
    execute_spec(ctx, &spec).await
}

pub fn build_get_group_invite_box_list_spec(
    ctx: &ZaloContext,
    params: Option<GroupInviteBoxListParams>,
) -> Result<RequestSpec> {
    let p = params.unwrap_or_default();
    let base = format!("{}/api/group/inv-box/list", service_url(ctx, "group")?);
    let req_params = json!({
        "mpage": p.mpage.unwrap_or(1),
        "page": p.page.unwrap_or(0),
        "invPerPage": p.count.unwrap_or(12),
        "mcount": p.mcount.unwrap_or(10),
        "lastGroupId": Value::Null,
        "avatar_size": 120,
        "member_avatar_size": 120,
    });
    build_get_encrypted_spec(ctx, &base, &req_params)
}

pub async fn get_group_invite_box_list(
    ctx: &ZaloContext,
    params: Option<GroupInviteBoxListParams>,
) -> Result<Value> {
    let spec = build_get_group_invite_box_list_spec(ctx, params)?;
    execute_spec(ctx, &spec).await
}

pub fn build_review_pending_member_request_spec(
    ctx: &ZaloContext,
    params: ReviewPendingMemberOptions,
    group_id: &str,
) -> Result<RequestSpec> {
    let base = format!(
        "{}/api/group/pending-mems/review",
        service_url(ctx, "group")?
    );
    let req_params = json!({
        "grid": group_id,
        "members": params.members,
        "isApprove": if params.is_approve { 1 } else { 0 },
    });
    build_get_encrypted_spec(ctx, &base, &req_params)
}

pub async fn review_pending_member_request(
    ctx: &ZaloContext,
    params: ReviewPendingMemberOptions,
    group_id: &str,
) -> Result<Value> {
    if group_id.is_empty() {
        return Err(ZaloApiError {
            message: "Missing group id".to_string(),
            code: None,
        }
        .into());
    }
    let spec = build_review_pending_member_request_spec(ctx, params, group_id)?;
    execute_spec(ctx, &spec).await
}
