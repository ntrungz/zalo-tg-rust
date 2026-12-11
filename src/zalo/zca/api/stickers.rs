use crate::zalo::zca::api::{build_get_encrypted_spec, execute_spec, service_url};
use crate::zalo::zca::context::ZaloContext;
use crate::zalo::zca::http::RequestSpec;
use crate::zalo::zca::models::ZaloApiError;
use anyhow::Result;
use futures_util::future::join_all;
use serde_json::{json, Value};

pub fn build_get_sticker_detail_spec(ctx: &ZaloContext, sticker_id: i64) -> Result<RequestSpec> {
    let base = format!(
        "{}/api/message/sticker/sticker_detail",
        service_url(ctx, "sticker")?
    );
    let params = json!({ "sid": sticker_id });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn get_stickers_detail(ctx: &ZaloContext, sticker_ids: &[i64]) -> Result<Value> {
    if sticker_ids.is_empty() {
        return Err(ZaloApiError {
            message: "Missing sticker id".to_string(),
            code: None,
        }
        .into());
    }
    let futs = sticker_ids.iter().map(|&sid| async move {
        let spec = build_get_sticker_detail_spec(ctx, sid)?;
        execute_spec(ctx, &spec).await
    });
    let results = join_all(futs).await;
    let stickers: Vec<Value> = results.into_iter().filter_map(|r| r.ok()).collect();
    Ok(Value::Array(stickers))
}

pub fn build_get_sticker_category_detail_spec(
    ctx: &ZaloContext,
    category_id: i64,
) -> Result<RequestSpec> {
    let base = format!(
        "{}/api/message/sticker/category/sticker_detail",
        service_url(ctx, "sticker")?
    );
    let params = json!({ "cid": category_id });
    build_get_encrypted_spec(ctx, &base, &params)
}

pub async fn get_sticker_category_detail(ctx: &ZaloContext, category_id: i64) -> Result<Value> {
    let spec = build_get_sticker_category_detail_spec(ctx, category_id)?;
    execute_spec(ctx, &spec).await
}
