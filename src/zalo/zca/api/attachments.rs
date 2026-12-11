use crate::zalo::zca::api::{encrypt_params, service_url};
use crate::zalo::zca::context::ZaloContext;
use crate::zalo::zca::crypto::md5_large_file;
use crate::zalo::zca::http::{make_url, request_multipart, resolve_response};
use crate::zalo::zca::models::{val_str, AttachmentSource, ThreadType, ZaloApiError};
use anyhow::{anyhow, Result};
use futures_util::future::join_all;
use reqwest::multipart::{Form, Part};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::time::Duration;
use tokio::sync::oneshot;

const UPLOAD_CALLBACK_TTL: Duration = Duration::from_secs(300);

pub(crate) fn file_extension_lower(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

pub(crate) fn file_basename(name: &str) -> String {
    Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name)
        .to_string()
}

pub async fn upload_attachment(
    ctx: &ZaloContext,
    sources: Vec<AttachmentSource>,
    thread_id: &str,
    thread_type: ThreadType,
) -> Result<Vec<Value>> {
    if sources.is_empty() {
        return Err(ZaloApiError {
            message: "Missing sources".to_string(),
            code: None,
        }
        .into());
    }
    if thread_id.is_empty() {
        return Err(ZaloApiError {
            message: "Missing threadId".to_string(),
            code: None,
        }
        .into());
    }

    let sharefile = ctx.settings.pointer("/features/sharefile");
    let max_file = sharefile
        .and_then(|s| s.get("max_file"))
        .and_then(|v| v.as_u64())
        .unwrap_or(50) as usize;
    if sources.len() > max_file {
        return Err(ZaloApiError {
            message: format!("Exceed maximum file of {max_file}"),
            code: None,
        }
        .into());
    }

    let max_size_mb = sharefile
        .and_then(|s| s.get("max_size_share_file_v3"))
        .and_then(|v| v.as_u64())
        .unwrap_or(1024);
    let max_size_bytes = max_size_mb * 1024 * 1024;
    let chunk_size = sharefile
        .and_then(|s| s.get("chunk_size_file"))
        .and_then(|v| v.as_u64())
        .unwrap_or(1_048_576) as usize;
    let restricted: Vec<String> = sharefile
        .and_then(|s| s.get("restricted_ext_file"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_ascii_lowercase()))
                .collect()
        })
        .unwrap_or_default();

    let file_service = service_url(ctx, "file")?;
    let is_group = thread_type == ThreadType::Group;
    let base_endpoint = format!(
        "{file_service}/api/{}/",
        if is_group { "group" } else { "message" }
    );
    let type_param = if is_group { "11" } else { "2" };
    let mut client_id = chrono::Utc::now().timestamp_millis();

    struct PreparedUpload {
        file_type: &'static str,
        url_path: &'static str,
        file_name: String,
        total_size: u64,
        width: u32,
        height: u32,
        bytes: Vec<u8>,
        base_params: Map<String, Value>,
        total_chunk: usize,
    }

    let mut prepared = Vec::with_capacity(sources.len());

    for source in sources {
        let (file_name, ext, bytes, opt_meta) = match source {
            AttachmentSource::Path(path) => {
                if !path.exists() {
                    return Err(ZaloApiError {
                        message: "File not found".to_string(),
                        code: None,
                    }
                    .into());
                }
                let path_str = path.to_string_lossy().to_string();
                let ext = file_extension_lower(&path_str);
                let fname = file_basename(&path_str);
                let data = tokio::fs::read(&path).await?;
                (fname, ext, data, None)
            }
            AttachmentSource::Bytes {
                filename,
                data,
                metadata,
            } => {
                if filename.is_empty() {
                    return Err(ZaloApiError {
                        message: "Missing filename".to_string(),
                        code: None,
                    }
                    .into());
                }
                let ext = file_extension_lower(&filename);
                (filename, ext, data, metadata)
            }
        };

        if restricted.iter().any(|r| r == &ext) {
            return Err(ZaloApiError {
                message: format!("File extension \"{ext}\" is not allowed"),
                code: None,
            }
            .into());
        }

        let total_size = opt_meta
            .as_ref()
            .map(|m| m.total_size)
            .unwrap_or_else(|| bytes.len() as u64);
        if total_size > max_size_bytes {
            return Err(ZaloApiError {
                message: format!("File {file_name} size exceed maximum size of {max_size_mb}MB"),
                code: None,
            }
            .into());
        }

        let (file_type, url_path, width, height) = match ext.as_str() {
            "jpg" | "jpeg" | "png" | "webp" => {
                let (w, h) = if let Some(m) = opt_meta {
                    (m.width, m.height)
                } else {
                    let img = image::load_from_memory(&bytes)
                        .map_err(|e| anyhow!("Failed to read image dimensions: {e}"))?;
                    (img.width(), img.height())
                };
                ("image", "photo_original/upload", w, h)
            }
            "mp4" => ("video", "asyncfile/upload", 0, 0),
            _ => ("others", "asyncfile/upload", 0, 0),
        };

        let total_chunk = ((total_size as usize + chunk_size - 1) / chunk_size).max(1);
        let mut base_params = Map::new();
        if is_group {
            base_params.insert("grid".to_string(), json!(thread_id));
        } else {
            base_params.insert("toid".to_string(), json!(thread_id));
        }
        base_params.insert("totalChunk".to_string(), json!(total_chunk));
        base_params.insert("fileName".to_string(), json!(file_name));
        base_params.insert("clientId".to_string(), json!(client_id));
        client_id += 1;
        base_params.insert("totalSize".to_string(), json!(total_size));
        base_params.insert("imei".to_string(), json!(ctx.imei));
        base_params.insert("isE2EE".to_string(), json!(0));
        base_params.insert("jxl".to_string(), json!(0));

        prepared.push(PreparedUpload {
            file_type,
            url_path,
            file_name,
            total_size,
            width,
            height,
            bytes,
            base_params,
            total_chunk,
        });
    }

    let upload_futs = prepared.into_iter().map(|item| {
        let base_endpoint = base_endpoint.clone();
        async move {
            let mut final_result: Option<Value> = None;

            for chunk_idx in 0..item.total_chunk {
                let mut params = item.base_params.clone();
                params.insert("chunkId".to_string(), json!(chunk_idx + 1));
                let encrypted = encrypt_params(ctx, &Value::Object(params))?;
                let upload_url = make_url(
                    ctx,
                    &format!("{base_endpoint}{}", item.url_path),
                    &[
                        ("type", type_param.to_string()),
                        ("params", encrypted),
                    ],
                    true,
                )?;

                let start = chunk_idx * chunk_size;
                let end = ((chunk_idx + 1) * chunk_size).min(item.bytes.len());
                let slice = item.bytes[start..end].to_vec();
                let part = Part::bytes(slice)
                    .file_name(item.file_name.clone())
                    .mime_str("application/octet-stream")?;
                let form = Form::new().part("chunkContent", part);

                let resp = request_multipart(ctx, &upload_url, form, None).await?;
                let res_data = resolve_response(ctx, resp, true).await?;

                let file_id = res_data.get("fileId").map(val_str).unwrap_or_default();
                let photo_id = res_data.get("photoId").map(val_str).unwrap_or_default();
                if file_id == "-1" || photo_id == "-1" {
                    continue;
                }

                if item.file_type == "image" {
                    final_result = Some(json!({
                        "fileType": "image",
                        "width": item.width,
                        "height": item.height,
                        "totalSize": item.total_size,
                        "hdSize": item.total_size,
                        "finished": res_data.get("finished").cloned().unwrap_or(Value::Null),
                        "normalUrl": res_data.get("normalUrl").cloned().unwrap_or(Value::Null),
                        "hdUrl": res_data.get("hdUrl").cloned().unwrap_or(Value::Null),
                        "thumbUrl": res_data.get("thumbUrl").cloned().unwrap_or(Value::Null),
                        "chunkId": res_data.get("chunkId").cloned().unwrap_or(Value::Null),
                        "photoId": res_data.get("photoId").cloned().unwrap_or(Value::Null),
                        "clientFileId": res_data.get("clientFileId").cloned().unwrap_or(Value::Null),
                    }));
                } else {
                    let (tx, rx) = oneshot::channel::<(String, String)>();
                    {
                        let mut cbs = ctx
                            .upload_callbacks
                            .lock()
                            .expect("upload_callbacks mutex poisoned");
                        cbs.insert(file_id.clone(), tx);
                    }

                    let ws_res = tokio::time::timeout(UPLOAD_CALLBACK_TTL, rx).await;
                    let (cb_file_id, file_url) = match ws_res {
                        Ok(Ok(pair)) => pair,
                        Ok(Err(_)) => {
                            return Err(anyhow!("Upload callback channel closed for fileId={file_id}"));
                        }
                        Err(_) => {
                            ctx.upload_callbacks
                                .lock()
                                .expect("upload_callbacks mutex poisoned")
                                .remove(&file_id);
                            return Err(anyhow!("Timed out waiting for upload callback for fileId={file_id}"));
                        }
                    };

                    let checksum = md5_large_file(&item.bytes).data;
                    let mut merged = res_data.as_object().cloned().unwrap_or_default();
                    merged.insert("fileType".to_string(), json!(item.file_type));
                    merged.insert("fileUrl".to_string(), json!(file_url));
                    merged.insert("fileId".to_string(), json!(cb_file_id));
                    merged.insert("totalSize".to_string(), json!(item.total_size));
                    merged.insert("fileName".to_string(), json!(item.file_name));
                    merged.insert("checksum".to_string(), json!(checksum));
                    final_result = Some(Value::Object(merged));
                }
            }

            final_result.ok_or_else(|| anyhow!("Upload completed without final file/photo ID"))
        }
    });

    let settled = join_all(upload_futs).await;
    let mut results = Vec::with_capacity(settled.len());
    for res in settled {
        results.push(res?);
    }
    Ok(results)
}
