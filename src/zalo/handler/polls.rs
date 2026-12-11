use crate::config;
use crate::store::{msg_store, poll_store, PollEntry, PollOptionEntry, ZaloQuoteData};
use crate::util::format::{escape_html, group_caption};
use crate::zalo::handler::media::{tg_edit_message_text, tg_send_message, tg_send_poll};
use crate::zalo::types::ZaloMediaContent;
use crate::zalo::zca::models::ThreadType;
use crate::zalo::zca::ZaloApi;
use anyhow::Result;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct PollOptionView {
    pub option_id: i64,
    pub content: String,
    pub votes: i64,
}

pub fn build_score_text(header: &str, options: &[PollOptionView], closed: bool) -> String {
    let total: i64 = options.iter().map(|o| o.votes).sum();
    let lines: Vec<String> = options
        .iter()
        .map(|o| {
            let pct = if total > 0 {
                ((o.votes as f64 / total as f64) * 100.0).round() as usize
            } else {
                0
            };
            let filled = ((pct as f64) / 10.0).round().clamp(0.0, 10.0) as usize;
            let bar = format!("{}{}", "█".repeat(filled), "░".repeat(10 - filled));
            format!(
                "{}\n  {bar} {} phiếu ({pct}%)",
                escape_html(&o.content),
                o.votes
            )
        })
        .collect();

    let status = if closed { " <i>[Đã đóng]</i>" } else { "" };
    format!(
        "📊 <b>{}</b>{status}\n\nTổng: {total} phiếu\n\n{}",
        escape_html(header),
        lines.join("\n\n")
    )
}

#[derive(Debug, Clone, Default)]
pub struct ParsedPollDetail {
    pub options: Vec<PollOptionView>,
    pub allow_multi_choices: bool,
    pub closed: bool,
    pub num_vote: i64,
}

pub fn parse_poll_detail(val: &Value) -> ParsedPollDetail {
    let root = val.get("data").unwrap_or(val);
    let options = root
        .get("options")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|o| PollOptionView {
                    option_id: o.get("option_id").and_then(|v| v.as_i64()).unwrap_or(0),
                    content: o
                        .get("content")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    votes: o.get("votes").and_then(|v| v.as_i64()).unwrap_or(0),
                })
                .collect()
        })
        .unwrap_or_default();
    let allow_multi_choices = root
        .get("allow_multi_choices")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let closed = root
        .get("closed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let num_vote = root.get("num_vote").and_then(|v| v.as_i64()).unwrap_or(0);
    ParsedPollDetail {
        options,
        allow_multi_choices,
        closed,
        num_vote,
    }
}

pub async fn handle_poll_message(
    api: &ZaloApi,
    media: &ZaloMediaContent,
    zalo_id: &str,
    thread_type: u8,
    topic_id: i64,
    bridge_sender_name: &str,
    silent: bool,
    tg_base: &Value,
    zalo_msg_ids: &[String],
    zalo_quote_data: &ZaloQuoteData,
) -> Result<()> {
    let params: Value = media
        .params
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| json!({}));

    let poll_id = params.get("pollId").and_then(|v| v.as_i64());
    let question = params
        .get("question")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let is_anonymous = params
        .get("isAnonymous")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let action = media.action.as_deref().unwrap_or("");

    println!("[ZaloHandler] Poll event: action=\"{action}\" pollId={poll_id:?}");
    let Some(poll_id) = poll_id.filter(|&id| id != 0) else {
        return Ok(());
    };

    let poll_detail = match api.get_poll_detail(poll_id).await {
        Ok(v) => {
            let parsed = parse_poll_detail(&v);
            let summary: Vec<String> = parsed
                .options
                .iter()
                .map(|o| format!("{}={}", o.content, o.votes))
                .collect();
            println!(
                "[ZaloHandler] Poll detail: num_vote={} options={}",
                parsed.num_vote,
                summary.join(",")
            );
            Some(parsed)
        }
        Err(err) => {
            eprintln!("[ZaloHandler] getPollDetail failed: {err}");
            None
        }
    };

    let existing_entry = poll_store().get_by_poll_id(poll_id);
    println!(
        "[ZaloHandler] Poll existingEntry={}",
        if existing_entry.is_some() {
            "found"
        } else {
            "NOT found"
        }
    );

    let group_id = config::get().telegram.group_id;

    if action == "create" && existing_entry.is_none() {
        let options = poll_detail
            .as_ref()
            .map(|d| d.options.clone())
            .unwrap_or_default();
        if options.len() < 2 {
            let text = if thread_type == ThreadType::Group.as_u8() {
                format!(
                    "{}📊 <b>{}</b>\n<i>Cuộc bình chọn mới ({} lựa chọn)</i>",
                    group_caption(bridge_sender_name),
                    escape_html(&question),
                    options.len()
                )
            } else {
                format!("📊 <b>{}</b>", escape_html(&question))
            };
            let mut extra = tg_base.clone();
            extra["parse_mode"] = json!("HTML");
            let sent = tg_send_message(group_id, &text, extra).await?;
            msg_store().save(sent.message_id, zalo_msg_ids, zalo_quote_data.clone());
            return Ok(());
        }

        let header = if thread_type == ThreadType::Group.as_u8() {
            format!("{bridge_sender_name} tạo bình chọn")
        } else {
            "Bình chọn mới".to_string()
        };

        let mut poll_extra = tg_base.clone();
        poll_extra["is_anonymous"] = json!(is_anonymous);
        poll_extra["allows_multiple_answers"] = json!(poll_detail
            .as_ref()
            .map(|d| d.allow_multi_choices)
            .unwrap_or(false));

        let tg_poll_msg = tg_send_poll(
            group_id,
            &question,
            options.iter().map(|o| o.content.clone()).collect(),
            poll_extra,
        )
        .await?;

        let closed = poll_detail.as_ref().map(|d| d.closed).unwrap_or(false);
        let score_text = build_score_text(&header, &options, closed);
        let tg_score_msg = tg_send_message(
            group_id,
            &score_text,
            json!({
                "message_thread_id": topic_id,
                "parse_mode": "HTML",
                "disable_notification": silent,
            }),
        )
        .await?;

        poll_store().save(PollEntry {
            poll_id,
            zalo_group_id: zalo_id.to_string(),
            tg_poll_msg_id: tg_poll_msg.message_id,
            tg_orig_poll_msg_id: None,
            tg_poll_uuid: tg_poll_msg
                .poll
                .as_ref()
                .map(|p| p.id.clone())
                .unwrap_or_default(),
            tg_score_msg_id: tg_score_msg.message_id,
            tg_thread_id: topic_id,
            options: options
                .iter()
                .map(|o| PollOptionEntry {
                    option_id: o.option_id,
                    content: o.content.clone(),
                })
                .collect(),
        });
        msg_store().save(
            tg_poll_msg.message_id,
            zalo_msg_ids,
            zalo_quote_data.clone(),
        );
        return Ok(());
    }

    // Vote update (or unknown existing poll after restart)
    tokio::time::sleep(Duration::from_millis(800)).await;
    let updated_detail = match api.get_poll_detail(poll_id).await {
        Ok(v) => Some(parse_poll_detail(&v)),
        Err(_) => poll_detail,
    };
    let header = if thread_type == ThreadType::Group.as_u8() {
        format!("{bridge_sender_name} vừa bình chọn")
    } else {
        "Cập nhật bình chọn".to_string()
    };
    let detail_options = updated_detail
        .as_ref()
        .map(|d| d.options.clone())
        .unwrap_or_default();
    let score_options = if !detail_options.is_empty() {
        detail_options.clone()
    } else {
        existing_entry
            .as_ref()
            .map(|e| {
                e.options
                    .iter()
                    .map(|o| PollOptionView {
                        option_id: o.option_id,
                        content: o.content.clone(),
                        votes: 0,
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let closed = updated_detail.as_ref().map(|d| d.closed).unwrap_or(false);
    let score_text = build_score_text(&header, &score_options, closed);

    let summary: Vec<String> = detail_options
        .iter()
        .map(|o| format!("{}={}", o.content, o.votes))
        .collect();
    println!("[ZaloHandler] Poll {poll_id} score: {}", summary.join(","));

    if let Some(entry) = existing_entry {
        let reply_markup = if closed {
            json!({ "inline_keyboard": [] })
        } else {
            json!({ "inline_keyboard": [[{ "text": "🔒 Khoá bình chọn", "callback_data": format!("lock_poll:{poll_id}") }]] })
        };
        match tg_edit_message_text(
            group_id,
            entry.tg_score_msg_id,
            &score_text,
            json!({
                "parse_mode": "HTML",
                "reply_markup": reply_markup,
            }),
        )
        .await
        {
            Ok(_) => println!("[ZaloHandler] Poll {poll_id} score message edited OK"),
            Err(edit_err) => {
                eprintln!("[ZaloHandler] Poll {poll_id} edit failed, sending new: {edit_err}");
                let new_score = tg_send_message(
                    group_id,
                    &score_text,
                    json!({
                        "message_thread_id": entry.tg_thread_id,
                        "parse_mode": "HTML",
                        "reply_parameters": {
                            "message_id": entry.tg_poll_msg_id,
                            "allow_sending_without_reply": true,
                        },
                    }),
                )
                .await?;
                poll_store().update_score_msg(poll_id, new_score.message_id);
            }
        }
    } else {
        let mut extra = tg_base.clone();
        extra["parse_mode"] = json!("HTML");
        let sent = tg_send_message(group_id, &score_text, extra).await?;
        msg_store().save(sent.message_id, zalo_msg_ids, zalo_quote_data.clone());
    }
    Ok(())
}

pub async fn handle_update_board_poll(api: &ZaloApi, data: &Value, poll_id: i64) -> Result<()> {
    println!("[ZaloHandler] group_event update_board pollId={poll_id}");
    let Some(entry) = poll_store().get_by_poll_id(poll_id) else {
        println!("[ZaloHandler] update_board pollId={poll_id} not in pollStore (no TG mapping)");
        return Ok(());
    };

    tokio::time::sleep(Duration::from_millis(600)).await;
    let Ok(raw_detail) = api.get_poll_detail(poll_id).await else {
        return Ok(());
    };
    let detail = parse_poll_detail(&raw_detail);
    if detail.options.is_empty() {
        return Ok(());
    }

    let actor_name = data
        .get("updateMembers")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|m| m.get("dName"))
        .and_then(|v| v.as_str())
        .or_else(|| data.get("creatorId").and_then(|v| v.as_str()))
        .unwrap_or("");
    let header = if !actor_name.is_empty() {
        format!("{actor_name} vừa bình chọn")
    } else {
        "Cập nhật bình chọn".to_string()
    };
    let score_text = build_score_text(&header, &detail.options, detail.closed);
    let summary: Vec<String> = detail
        .options
        .iter()
        .map(|o| format!("{}={}", o.content, o.votes))
        .collect();
    println!("[ZaloHandler] Poll {poll_id} update: {}", summary.join(","));

    let group_id = config::get().telegram.group_id;
    let reply_markup = if detail.closed {
        json!({ "inline_keyboard": [] })
    } else {
        json!({ "inline_keyboard": [[{ "text": "🔒 Khoá bình chọn", "callback_data": format!("lock_poll:{poll_id}") }]] })
    };

    if tg_edit_message_text(
        group_id,
        entry.tg_score_msg_id,
        &score_text,
        json!({
            "parse_mode": "HTML",
            "reply_markup": reply_markup,
        }),
    )
    .await
    .is_err()
    {
        let new_score = tg_send_message(
            group_id,
            &score_text,
            json!({
                "message_thread_id": entry.tg_thread_id,
                "parse_mode": "HTML",
                "reply_parameters": {
                    "message_id": entry.tg_poll_msg_id,
                    "allow_sending_without_reply": true,
                },
                "reply_markup": reply_markup,
            }),
        )
        .await?;
        poll_store().update_score_msg(poll_id, new_score.message_id);
    }

    Ok(())
}
