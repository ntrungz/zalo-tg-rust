use crate::zalo::zca::api::attachments::{file_basename, file_extension_lower, upload_attachment};
use crate::zalo::zca::api::{build_post_form_spec, encrypt_params, execute_spec, service_url};
use crate::zalo::zca::context::ZaloContext;
use crate::zalo::zca::crypto::md5_large_file;
use crate::zalo::zca::http::{make_url, request, request_multipart, resolve_response, RequestSpec};
use crate::zalo::zca::models::{
    val_str, AttachmentSource, MessageContent, MessageStyle, ReactionDest, Reactions,
    SendMessageMention, SendMessageQuote, SendVideoOptions, SendVoiceOptions, ThreadType,
    UndoOptions, ZaloApiError,
};
use anyhow::{anyhow, Result};
use reqwest::multipart::{Form, Part};
use reqwest::Method;
use serde_json::{json, Map, Value};

fn get_client_message_type(msg_type: &str) -> u32 {
    match msg_type {
        "webchat" => 1,
        "chat.voice" => 31,
        "chat.photo" => 32,
        "chat.sticker" => 36,
        "chat.doodle" => 37,
        "chat.recommended" | "chat.link" => 38,
        "chat.location.new" => 43,
        "chat.video.msg" => 44,
        "share.file" => 46,
        "chat.gif" => 49,
        _ => 1,
    }
}

fn prepare_qmsg_attach(quote: &SendMessageQuote) -> Value {
    if quote.content.is_string() {
        return quote.property_ext.clone();
    }
    if quote.msg_type == "chat.todo" {
        return json!({
            "properties": {
                "color": 0,
                "size": 0,
                "type": 0,
                "subType": 0,
                "ext": "{\"shouldParseLinkOrContact\":0}"
            }
        });
    }
    let mut obj = quote.content.as_object().cloned().unwrap_or_default();
    let thumb = obj.get("thumb").cloned().unwrap_or(Value::Null);
    let href = obj.get("href").cloned().unwrap_or(Value::Null);
    obj.insert("thumbUrl".to_string(), thumb);
    obj.insert("oriUrl".to_string(), href.clone());
    obj.insert("normalUrl".to_string(), href);
    Value::Object(obj)
}

fn prepare_qmsg(quote: &SendMessageQuote) -> String {
    if quote.msg_type == "chat.todo" {
        if let Some(params_str) = quote.content.get("params").and_then(|v| v.as_str()) {
            if let Ok(parsed) = serde_json::from_str::<Value>(params_str) {
                if let Some(s) = parsed.pointer("/item/content").and_then(|v| v.as_str()) {
                    return s.to_string();
                }
            }
        }
    }
    String::new()
}

fn build_mentions(
    thread_type: ThreadType,
    msg: &str,
    mentions: &[SendMessageMention],
) -> Result<Vec<Value>> {
    if thread_type != ThreadType::Group {
        return Ok(Vec::new());
    }
    let mut total_len = 0usize;
    let mut out = Vec::new();
    for m in mentions {
        if !m.uid.is_empty() && m.len > 0 {
            total_len += m.len;
            out.push(json!({
                "pos": m.pos,
                "uid": m.uid,
                "len": m.len,
                "type": if m.uid == "-1" { 1 } else { 0 },
            }));
        }
    }
    if total_len > msg.encode_utf16().count() {
        return Err(ZaloApiError {
            message: "Invalid mentions: total mention characters exceed message length".to_string(),
            code: None,
        }
        .into());
    }
    Ok(out)
}

fn apply_styles(params: &mut Map<String, Value>, styles: &[MessageStyle]) {
    if styles.is_empty() {
        return;
    }
    let formatted: Vec<Value> = styles
        .iter()
        .map(|s| {
            let st = if s.st == "ind_$" {
                "ind_10".to_string()
            } else {
                s.st.clone()
            };
            json!({
                "start": s.start,
                "len": s.len,
                "st": st,
            })
        })
        .collect();
    let text_props = json!({
        "styles": formatted,
        "ver": 0,
    });
    params.insert(
        "textProperties".to_string(),
        Value::String(text_props.to_string()),
    );
}

fn apply_urgency(params: &mut Map<String, Value>, urgency: Option<u8>) {
    if let Some(u @ (1 | 2)) = urgency {
        params.insert("metaData".to_string(), json!({ "urgency": u }));
    }
}

pub fn build_send_message_text_spec(
    ctx: &ZaloContext,
    content: &MessageContent,
    thread_id: &str,
    thread_type: ThreadType,
    client_id: i64,
) -> Result<RequestSpec> {
    if content.msg.is_empty() {
        return Err(ZaloApiError {
            message: "Missing message content".to_string(),
            code: None,
        }
        .into());
    }

    let is_group = thread_type == ThreadType::Group;
    let mentions_final = build_mentions(thread_type, &content.msg, &content.mentions)?;
    let has_mentions = !mentions_final.is_empty() && is_group;

    if let Some(ref quote) = content.quote {
        if !quote.content.is_string() && quote.msg_type == "webchat" {
            return Err(ZaloApiError {
                message: "This kind of `webchat` quote type is not available".to_string(),
                code: None,
            }
            .into());
        }
        if quote.msg_type == "group.poll" {
            return Err(ZaloApiError {
                message: "The `group.poll` quote type is not available".to_string(),
                code: None,
            }
            .into());
        }
    }

    let mut params = Map::new();
    let ttl = content.ttl.unwrap_or(0);

    if let Some(ref quote) = content.quote {
        if is_group {
            params.insert("grid".to_string(), json!(thread_id));
            params.insert("visibility".to_string(), json!(0));
            params.insert(
                "qmsgAttach".to_string(),
                Value::String(prepare_qmsg_attach(quote).to_string()),
            );
        } else {
            params.insert("toid".to_string(), json!(thread_id));
            params.insert("imei".to_string(), json!(ctx.imei));
        }
        params.insert("message".to_string(), json!(content.msg));
        params.insert("clientId".to_string(), json!(client_id));
        if has_mentions {
            params.insert(
                "mentionInfo".to_string(),
                Value::String(Value::Array(mentions_final).to_string()),
            );
        }
        params.insert("qmsgOwner".to_string(), json!(quote.uid_from));
        params.insert("qmsgId".to_string(), json!(quote.msg_id));
        params.insert("qmsgCliId".to_string(), json!(quote.cli_msg_id));
        params.insert(
            "qmsgType".to_string(),
            json!(get_client_message_type(&quote.msg_type)),
        );
        params.insert("qmsgTs".to_string(), json!(quote.ts));
        let qmsg = if let Some(s) = quote.content.as_str() {
            s.to_string()
        } else {
            prepare_qmsg(quote)
        };
        params.insert("qmsg".to_string(), json!(qmsg));
        params.insert("qmsgTTL".to_string(), json!(quote.ttl));
        params.insert("ttl".to_string(), json!(ttl));
    } else {
        params.insert("message".to_string(), json!(content.msg));
        params.insert("clientId".to_string(), json!(client_id));
        if has_mentions {
            params.insert(
                "mentionInfo".to_string(),
                Value::String(Value::Array(mentions_final).to_string()),
            );
        }
        if is_group {
            params.insert("visibility".to_string(), json!(0));
            params.insert("grid".to_string(), json!(thread_id));
        } else {
            params.insert("imei".to_string(), json!(ctx.imei));
            params.insert("toid".to_string(), json!(thread_id));
        }
        params.insert("ttl".to_string(), json!(ttl));
    }

    apply_styles(&mut params, &content.styles);
    apply_urgency(&mut params, content.urgency);

    let sub_path = if content.quote.is_some() {
        "quote"
    } else if is_group {
        if has_mentions {
            "mention"
        } else {
            "sendmsg"
        }
    } else {
        "sms"
    };

    let base_url = if is_group {
        format!("{}/api/group/{sub_path}", service_url(ctx, "group")?)
    } else {
        format!("{}/api/message/{sub_path}", service_url(ctx, "chat")?)
    };

    build_post_form_spec(
        ctx,
        &base_url,
        &[("nretry", "0".to_string())],
        &Value::Object(params),
    )
}

async fn upthumb(
    ctx: &ZaloContext,
    source: &AttachmentSource,
    base_attach_url: &str,
) -> Result<Value> {
    let bytes = match source {
        AttachmentSource::Path(p) => tokio::fs::read(p).await?,
        AttachmentSource::Bytes { data, .. } => data.clone(),
    };
    let params = json!({
        "clientId": chrono::Utc::now().timestamp_millis(),
        "imei": ctx.imei,
    });
    let encrypted = encrypt_params(ctx, &params)?;
    let url = make_url(
        ctx,
        &format!("{base_attach_url}upthumb"),
        &[("params", encrypted)],
        true,
    )?;
    let part = Part::bytes(bytes).file_name("blob").mime_str("image/png")?;
    let form = Form::new().part("fileContent", part);
    let resp = request_multipart(ctx, &url, form, None).await?;
    resolve_response(ctx, resp, true).await
}

pub async fn send_message(
    ctx: &ZaloContext,
    mut content: MessageContent,
    thread_id: &str,
    thread_type: ThreadType,
) -> Result<Value> {
    if thread_id.is_empty() {
        return Err(ZaloApiError {
            message: "Missing threadId".to_string(),
            code: None,
        }
        .into());
    }
    if content.msg.is_empty() && content.attachments.is_empty() {
        return Err(ZaloApiError {
            message: "Missing message content".to_string(),
            code: None,
        }
        .into());
    }

    let max_file = ctx
        .settings
        .pointer("/features/sharefile/max_file")
        .and_then(|v| v.as_u64())
        .unwrap_or(50) as usize;
    if content.attachments.len() > max_file {
        return Err(ZaloApiError {
            message: format!("Exceed maximum file of {max_file}"),
            code: None,
        }
        .into());
    }

    let mut message_resp = Value::Null;
    let mut attachment_resps = Vec::new();

    if !content.attachments.is_empty() {
        let first_ext = match &content.attachments[0] {
            AttachmentSource::Path(p) => file_extension_lower(&p.to_string_lossy()),
            AttachmentSource::Bytes { filename, .. } => file_extension_lower(filename),
        };
        let is_single = content.attachments.len() == 1;
        let can_be_desc =
            is_single && matches!(first_ext.as_str(), "jpg" | "jpeg" | "png" | "webp");

        if (!can_be_desc && !content.msg.is_empty())
            || (!content.msg.is_empty() && content.quote.is_some())
        {
            let spec = build_send_message_text_spec(
                ctx,
                &content,
                thread_id,
                thread_type,
                chrono::Utc::now().timestamp_millis(),
            )?;
            message_resp = execute_spec(ctx, &spec).await?;
            content.msg.clear();
            content.mentions.clear();
        }

        let is_group = thread_type == ThreadType::Group;
        let file_service = service_url(ctx, "file")?;
        let base_attach_url = format!(
            "{file_service}/api/{}/",
            if is_group { "group" } else { "message" }
        );
        let upthumb_url = format!("{file_service}/api/message/");

        let mut gif_files = Vec::new();
        let mut normal_files = Vec::new();
        for src in std::mem::take(&mut content.attachments) {
            let ext = match &src {
                AttachmentSource::Path(p) => file_extension_lower(&p.to_string_lossy()),
                AttachmentSource::Bytes { filename, .. } => file_extension_lower(filename),
            };
            if ext == "gif" {
                gif_files.push(src);
            } else {
                normal_files.push(src);
            }
        }

        let mentions_final = build_mentions(thread_type, &content.msg, &content.mentions)?;
        let is_mentions_valid = !mentions_final.is_empty() && is_group && normal_files.len() == 1;
        let is_multi = normal_files.len() > 1;
        let group_layout_id = chrono::Utc::now().timestamp_millis().to_string();

        if !normal_files.is_empty() {
            let uploaded = upload_attachment(ctx, normal_files, thread_id, thread_type).await?;
            let total_in_group = uploaded.len();
            let mut client_id = chrono::Utc::now().timestamp_millis();

            for (idx, att) in uploaded.iter().enumerate() {
                let ft = att
                    .get("fileType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("others");
                let mut params = Map::new();
                let url_suffix = match ft {
                    "image" => {
                        params.insert(
                            "photoId".to_string(),
                            att.get("photoId").cloned().unwrap_or(Value::Null),
                        );
                        params.insert("clientId".to_string(), json!(client_id.to_string()));
                        client_id += 1;
                        params.insert("desc".to_string(), json!(content.msg));
                        params.insert(
                            "width".to_string(),
                            att.get("width").cloned().unwrap_or(json!(0)),
                        );
                        params.insert(
                            "height".to_string(),
                            att.get("height").cloned().unwrap_or(json!(0)),
                        );
                        if is_group {
                            params.insert("grid".to_string(), json!(thread_id));
                            params.insert(
                                "oriUrl".to_string(),
                                att.get("normalUrl").cloned().unwrap_or(Value::Null),
                            );
                        } else {
                            params.insert("toid".to_string(), json!(thread_id));
                            params.insert(
                                "normalUrl".to_string(),
                                att.get("normalUrl").cloned().unwrap_or(Value::Null),
                            );
                        }
                        params.insert(
                            "rawUrl".to_string(),
                            att.get("normalUrl").cloned().unwrap_or(Value::Null),
                        );
                        params.insert(
                            "hdUrl".to_string(),
                            att.get("hdUrl").cloned().unwrap_or(Value::Null),
                        );
                        params.insert(
                            "thumbUrl".to_string(),
                            att.get("thumbUrl").cloned().unwrap_or(Value::Null),
                        );
                        params.insert(
                            "hdSize".to_string(),
                            json!(val_str(att.get("totalSize").unwrap_or(&json!(0)))),
                        );
                        params.insert("zsource".to_string(), json!(-1));
                        params.insert("ttl".to_string(), json!(content.ttl.unwrap_or(0)));
                        params.insert("jcp".to_string(), json!("{\"convertible\":\"jxl\"}"));
                        if is_multi {
                            params.insert("groupLayoutId".to_string(), json!(group_layout_id));
                            params.insert("isGroupLayout".to_string(), json!(1));
                            params.insert("idInGroup".to_string(), json!(idx));
                            params.insert("totalItemInGroup".to_string(), json!(total_in_group));
                            params.insert(
                                "extMsgProp".to_string(),
                                json!(format!("{{\"groupMediaMsg\":{{\"groupLayoutId\":\"{group_layout_id}\"}}}}")),
                            );
                        }
                        if is_mentions_valid && can_be_desc && content.quote.is_none() {
                            params.insert(
                                "mentionInfo".to_string(),
                                Value::String(Value::Array(mentions_final.clone()).to_string()),
                            );
                        }
                        "photo_original/send"
                    }
                    _ => {
                        let fname = att.get("fileName").and_then(|v| v.as_str()).unwrap_or("");
                        params.insert(
                            "fileId".to_string(),
                            att.get("fileId").cloned().unwrap_or(Value::Null),
                        );
                        params.insert(
                            "checksum".to_string(),
                            att.get("checksum").cloned().unwrap_or(Value::Null),
                        );
                        params.insert("checksumSha".to_string(), json!(""));
                        params.insert("extention".to_string(), json!(file_extension_lower(fname)));
                        params.insert(
                            "totalSize".to_string(),
                            att.get("totalSize").cloned().unwrap_or(json!(0)),
                        );
                        params.insert("fileName".to_string(), json!(fname));
                        params.insert(
                            "clientId".to_string(),
                            att.get("clientFileId").cloned().unwrap_or(Value::Null),
                        );
                        params.insert("fType".to_string(), json!(1));
                        params.insert("fileCount".to_string(), json!(0));
                        params.insert("fdata".to_string(), json!("{}"));
                        if is_group {
                            params.insert("grid".to_string(), json!(thread_id));
                        } else {
                            params.insert("toid".to_string(), json!(thread_id));
                        }
                        params.insert(
                            "fileUrl".to_string(),
                            att.get("fileUrl").cloned().unwrap_or(Value::Null),
                        );
                        params.insert("zsource".to_string(), json!(-1));
                        params.insert("ttl".to_string(), json!(content.ttl.unwrap_or(0)));
                        "asyncfile/msg"
                    }
                };
                apply_urgency(&mut params, content.urgency);
                let spec = build_post_form_spec(
                    ctx,
                    &format!("{base_attach_url}{url_suffix}"),
                    &[("nretry", "0".to_string())],
                    &Value::Object(params),
                )?;
                attachment_resps.push(execute_spec(ctx, &spec).await?);
            }
        }

        for gif in gif_files {
            let thumb_res = upthumb(ctx, &gif, &upthumb_url).await?;
            let (fname, bytes, opt_meta) = match gif {
                AttachmentSource::Path(p) => {
                    let s = p.to_string_lossy().to_string();
                    let data = tokio::fs::read(&p).await?;
                    (file_basename(&s), data, None)
                }
                AttachmentSource::Bytes {
                    filename,
                    data,
                    metadata,
                } => (filename, data, metadata),
            };
            let (width, height, total_size) = if let Some(m) = opt_meta {
                (m.width, m.height, m.total_size)
            } else {
                let img = image::load_from_memory(&bytes)
                    .map_err(|e| anyhow!("Failed to read gif dimensions: {e}"))?;
                (img.width(), img.height(), bytes.len() as u64)
            };

            let mut params = Map::new();
            params.insert(
                "clientId".to_string(),
                json!(chrono::Utc::now().timestamp_millis().to_string()),
            );
            params.insert("fileName".to_string(), json!(fname));
            params.insert("totalSize".to_string(), json!(total_size));
            params.insert("width".to_string(), json!(width));
            params.insert("height".to_string(), json!(height));
            params.insert("msg".to_string(), json!(content.msg));
            params.insert("type".to_string(), json!(1));
            params.insert("ttl".to_string(), json!(content.ttl.unwrap_or(0)));
            if is_group {
                params.insert("visibility".to_string(), json!(0));
                params.insert("grid".to_string(), json!(thread_id));
            } else {
                params.insert("toid".to_string(), json!(thread_id));
            }
            params.insert(
                "thumb".to_string(),
                thumb_res.get("url").cloned().unwrap_or(Value::Null),
            );
            params.insert("checksum".to_string(), json!(md5_large_file(&bytes).data));
            params.insert("totalChunk".to_string(), json!(1));
            params.insert("chunkId".to_string(), json!(1));
            apply_urgency(&mut params, content.urgency);

            let encrypted = encrypt_params(ctx, &Value::Object(params))?;
            let gif_url = make_url(
                ctx,
                &format!("{base_attach_url}gif"),
                &[
                    ("nretry", "0".to_string()),
                    ("params", encrypted),
                    ("type", "1".to_string()),
                ],
                true,
            )?;
            let part = Part::bytes(bytes)
                .file_name(fname)
                .mime_str("application/octet-stream")?;
            let form = Form::new().part("chunkContent", part);
            let resp = request_multipart(ctx, &gif_url, form, None).await?;
            attachment_resps.push(resolve_response(ctx, resp, true).await?);
        }

        content.msg.clear();
    }

    if !content.msg.is_empty() {
        let spec = build_send_message_text_spec(
            ctx,
            &content,
            thread_id,
            thread_type,
            chrono::Utc::now().timestamp_millis(),
        )?;
        message_resp = execute_spec(ctx, &spec).await?;
    }

    Ok(json!({
        "message": message_resp,
        "attachment": attachment_resps,
    }))
}

pub fn build_send_voice_spec(
    ctx: &ZaloContext,
    options: &SendVoiceOptions,
    file_size: u64,
    thread_id: &str,
    thread_type: ThreadType,
    client_id: i64,
) -> Result<RequestSpec> {
    let is_group = thread_type == ThreadType::Group;
    let base = format!(
        "{}/api/{}/forward",
        service_url(ctx, "file")?,
        if is_group { "group" } else { "message" }
    );
    let msg_info = json!({
        "voiceUrl": options.voice_url,
        "m4aUrl": options.voice_url,
        "fileSize": file_size,
    })
    .to_string();

    let params = if is_group {
        json!({
            "grid": thread_id,
            "visibility": 0,
            "ttl": options.ttl.unwrap_or(0),
            "zsource": -1,
            "msgType": 3,
            "clientId": client_id.to_string(),
            "msgInfo": msg_info,
            "imei": ctx.imei,
        })
    } else {
        json!({
            "toId": thread_id,
            "ttl": options.ttl.unwrap_or(0),
            "zsource": -1,
            "msgType": 3,
            "clientId": client_id.to_string(),
            "msgInfo": msg_info,
            "imei": ctx.imei,
        })
    };

    build_post_form_spec(ctx, &base, &[], &params)
}

pub async fn send_voice(
    ctx: &ZaloContext,
    options: SendVoiceOptions,
    thread_id: &str,
    thread_type: ThreadType,
) -> Result<Value> {
    let head = request(ctx, &options.voice_url, Method::HEAD, None, None, true).await?;
    let file_size = if head.status().is_success() {
        head.headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    } else {
        0
    };

    let spec = build_send_voice_spec(
        ctx,
        &options,
        file_size,
        thread_id,
        thread_type,
        chrono::Utc::now().timestamp_millis(),
    )?;
    execute_spec(ctx, &spec).await
}

pub fn build_send_video_spec(
    ctx: &ZaloContext,
    options: &SendVideoOptions,
    file_size: u64,
    thread_id: &str,
    thread_type: ThreadType,
    client_id: i64,
) -> Result<RequestSpec> {
    let is_group = thread_type == ThreadType::Group;
    let base = format!(
        "{}/api/{}/forward",
        service_url(ctx, "file")?,
        if is_group { "group" } else { "message" }
    );

    let msg_info = json!({
        "videoUrl": options.video_url,
        "thumbUrl": options.thumbnail_url,
        "duration": options.duration.unwrap_or(0),
        "width": options.width.unwrap_or(1280),
        "height": options.height.unwrap_or(720),
        "fileSize": file_size,
        "properties": {
            "color": -1,
            "size": -1,
            "type": 1003,
            "subType": 0,
            "ext": {
                "sSrcType": -1,
                "sSrcStr": "",
                "msg_warning_type": 0,
            }
        },
        "title": options.msg.as_deref().unwrap_or(""),
    })
    .to_string();

    let params = if is_group {
        json!({
            "grid": thread_id,
            "visibility": 0,
            "clientId": client_id.to_string(),
            "ttl": options.ttl.unwrap_or(0),
            "zsource": 704,
            "msgType": 5,
            "msgInfo": msg_info,
            "imei": ctx.imei,
        })
    } else {
        json!({
            "toId": thread_id,
            "clientId": client_id.to_string(),
            "ttl": options.ttl.unwrap_or(0),
            "zsource": 704,
            "msgType": 5,
            "msgInfo": msg_info,
            "imei": ctx.imei,
        })
    };

    build_post_form_spec(ctx, &base, &[], &params)
}

pub async fn send_video(
    ctx: &ZaloContext,
    options: SendVideoOptions,
    thread_id: &str,
    thread_type: ThreadType,
) -> Result<Value> {
    let head = request(ctx, &options.video_url, Method::HEAD, None, None, true).await?;
    let file_size = if head.status().is_success() {
        head.headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    } else {
        0
    };

    let spec = build_send_video_spec(
        ctx,
        &options,
        file_size,
        thread_id,
        thread_type,
        chrono::Utc::now().timestamp_millis(),
    )?;
    execute_spec(ctx, &spec).await
}

pub fn build_undo_spec(
    ctx: &ZaloContext,
    payload: &UndoOptions,
    thread_id: &str,
    thread_type: ThreadType,
    client_id: i64,
) -> Result<RequestSpec> {
    let base = match thread_type {
        ThreadType::User => format!("{}/api/message/undo", service_url(ctx, "chat")?),
        ThreadType::Group => format!("{}/api/group/undomsg", service_url(ctx, "group")?),
    };

    let mut params = Map::new();
    params.insert("msgId".to_string(), json!(payload.msg_id));
    params.insert("clientId".to_string(), json!(client_id));
    params.insert("cliMsgIdUndo".to_string(), json!(payload.cli_msg_id));
    if thread_type == ThreadType::Group {
        params.insert("grid".to_string(), json!(thread_id));
        params.insert("visibility".to_string(), json!(0));
        params.insert("imei".to_string(), json!(ctx.imei));
    } else {
        params.insert("toid".to_string(), json!(thread_id));
    }

    build_post_form_spec(ctx, &base, &[], &Value::Object(params))
}

pub async fn undo(
    ctx: &ZaloContext,
    payload: UndoOptions,
    thread_id: &str,
    thread_type: ThreadType,
) -> Result<Value> {
    let spec = build_undo_spec(
        ctx,
        &payload,
        thread_id,
        thread_type,
        chrono::Utc::now().timestamp_millis(),
    )?;
    execute_spec(ctx, &spec).await
}

pub fn reaction_type_and_source(icon: &Reactions) -> (i64, i64) {
    let r_type = match icon {
        Reactions::Haha => 0,
        Reactions::Sad => 1,
        Reactions::Cry => 2,
        Reactions::Like => 3,
        Reactions::Dislike => 4,
        Reactions::Heart => 5,
        Reactions::TearsOfJoy => 7,
        Reactions::Kiss => 8,
        Reactions::VerySad => 16,
        Reactions::Angry => 20,
        Reactions::Cool => 21,
        Reactions::Nerd => 22,
        Reactions::BigSmile => 23,
        Reactions::Sunglasses => 26,
        Reactions::Love => 29,
        Reactions::Neutral => 30,
        Reactions::Wow => 32,
        Reactions::SadFace => 35,
        Reactions::Bye => 36,
        Reactions::Sleepy => 38,
        Reactions::Wipe => 39,
        Reactions::Dig => 42,
        Reactions::Anguish => 44,
        Reactions::Wink => 45,
        Reactions::Handclap => 46,
        Reactions::AngryFace => 47,
        Reactions::FChair => 48,
        Reactions::LChair => 49,
        Reactions::RChair => 50,
        Reactions::Confused => 51,
        Reactions::Silent => 52,
        Reactions::Surprise => 53,
        Reactions::Embarrassed => 54,
        Reactions::Afraid => 60,
        Reactions::Sad2 => 61,
        Reactions::BigLaugh => 62,
        Reactions::Rich => 63,
        Reactions::BrokenHeart => 65,
        Reactions::Shit => 66,
        Reactions::Sun => 67,
        Reactions::Ok => 68,
        Reactions::Peace => 69,
        Reactions::Thanks => 70,
        Reactions::Punch => 71,
        Reactions::Share => 72,
        Reactions::Pray => 73,
        Reactions::Beer => 99,
        Reactions::Rose => 120,
        Reactions::Fade => 121,
        Reactions::Birthday => 126,
        Reactions::Bomb => 127,
        Reactions::No => 131,
        Reactions::Bad => 132,
        Reactions::LoveYou => 133,
        Reactions::None | Reactions::Custom(_) => -1,
    };
    (r_type, 6)
}

pub fn build_add_reaction_spec(
    ctx: &ZaloContext,
    icon: &Reactions,
    dest: &ReactionDest,
    client_id: i64,
) -> Result<RequestSpec> {
    let base = match dest.thread_type {
        ThreadType::User => format!("{}/api/message/reaction", service_url(ctx, "reaction")?),
        ThreadType::Group => format!("{}/api/group/reaction", service_url(ctx, "reaction")?),
    };

    let (r_type, source) = reaction_type_and_source(icon);
    let r_icon = icon.as_str();
    let g_msg_id = dest.msg_id.parse::<i64>().unwrap_or(0);
    let c_msg_id = dest.cli_msg_id.parse::<i64>().unwrap_or(0);

    let msg_json = json!({
        "rMsg": [{
            "gMsgID": g_msg_id,
            "cMsgID": c_msg_id,
            "msgType": 1,
        }],
        "rIcon": r_icon,
        "rType": r_type,
        "source": source,
    })
    .to_string();

    let mut params = Map::new();
    params.insert(
        "react_list".to_string(),
        json!([{
            "message": msg_json,
            "clientId": client_id,
        }]),
    );
    if dest.thread_type == ThreadType::User {
        params.insert("toid".to_string(), json!(dest.thread_id));
    } else {
        params.insert("grid".to_string(), json!(dest.thread_id));
        params.insert("imei".to_string(), json!(ctx.imei));
    }

    build_post_form_spec(ctx, &base, &[], &Value::Object(params))
}

pub async fn add_reaction(ctx: &ZaloContext, icon: Reactions, dest: ReactionDest) -> Result<Value> {
    let spec = build_add_reaction_spec(ctx, &icon, &dest, chrono::Utc::now().timestamp_millis())?;
    let mut data = execute_spec(ctx, &spec).await?;
    if let Some(s) = data.get("msgIds").and_then(|v| v.as_str()) {
        if let Ok(parsed) = serde_json::from_str::<Value>(s) {
            data = json!({ "msgIds": parsed });
        }
    }
    Ok(data)
}
