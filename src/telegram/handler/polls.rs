use super::current_zalo_api;
use crate::config;
use crate::store::{poll_store, PollEntry, PollOptionEntry};
use crate::telegram::api::tg;
use crate::telegram::bot::Ctx;
use crate::telegram::types::{Message, Poll};
use crate::util::format::escape_html;
use crate::util::zalo_retry::with_zalo_retry;
use crate::zalo::zca::models::CreatePollOptions;
use crate::zalo::zca::ZaloApi;
use serde_json::{json, Value};

fn format_poll_score_text(
    options: &[(String, i64)],
    total: i64,
    closed: bool,
    from_tg: bool,
) -> String {
    let lines: Vec<String> = options
        .iter()
        .map(|(content, votes)| {
            let pct = if total > 0 {
                ((*votes as f64 / total as f64) * 100.0).round() as usize
            } else {
                0
            };
            let filled = (pct as f64 / 10.0).round() as usize;
            let filled = filled.min(10);
            let bar = format!("{}{}", "█".repeat(filled), "░".repeat(10 - filled));
            format!("{}\n  {bar} {votes} phiếu ({pct}%)", escape_html(content))
        })
        .collect();
    let status = if closed { " <i>[Đã đóng]</i>" } else { "" };
    let subtitle = if from_tg {
        "\n<i>(tạo từ Telegram)</i>"
    } else {
        ""
    };
    format!(
        "📊 <b>Kết quả bình chọn{status}</b>{subtitle}\n\nTổng: {total} phiếu\n\n{}",
        lines.join("\n\n")
    )
}

fn parse_poll_detail_options(detail: &Value) -> Option<(Vec<(String, i64)>, i64, bool)> {
    let opts = detail.get("options")?.as_array()?;
    let mut parsed = Vec::with_capacity(opts.len());
    let mut total = 0i64;
    for o in opts {
        let content = o
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let votes = o.get("votes").and_then(|v| v.as_i64()).unwrap_or(0);
        total += votes;
        parsed.push((content, votes));
    }
    let closed = detail
        .get("closed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Some((parsed, total, closed))
}

pub async fn forward_tg_poll(
    ctx: &Ctx,
    msg: &Message,
    tg_poll: &Poll,
    api: &ZaloApi,
    zalo_id: &str,
    thread_type_u8: u8,
    topic_id: i64,
) {
    crate::log_info!(
        "[TG→Zalo] Received TG poll: id={} question=\"{}\" is_anonymous={}",
        tg_poll.id,
        tg_poll.question,
        tg_poll.is_anonymous
    );

    if thread_type_u8 != 1 {
        let _ = ctx
            .reply(
                "❌ Chỉ tạo bình chọn được trong nhóm Zalo.",
                json!({ "message_thread_id": topic_id }),
            )
            .await;
        return;
    }

    let option_texts: Vec<String> = tg_poll.options.iter().map(|o| o.text.clone()).collect();
    let create_opts = CreatePollOptions {
        question: tg_poll.question.clone(),
        options: option_texts.clone(),
        expired_time: 0,
        allow_multi_choices: tg_poll.allows_multiple_answers,
        allow_add_new_option: false,
        hide_vote_preview: false,
        is_anonymous: false,
    };

    let created = match with_zalo_retry("create_poll", || {
        let opts = create_opts.clone();
        async move { api.create_poll(opts, zalo_id).await }
    })
    .await
    {
        Ok(v) => v,
        Err(err) => {
            crate::log_error!("[TG→Zalo] createPoll failed: {err}");
            let _ = tg()
                .send_message(
                    config::get().telegram.group_id,
                    "❌ Không thể tạo bình chọn trên Zalo.",
                    json!({ "message_thread_id": topic_id }),
                )
                .await;
            return;
        }
    };

    let poll_id = created
        .get("poll_id")
        .or_else(|| created.get("pollId"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        });

    crate::log_info!("[TG→Zalo] Zalo poll created: pollId={:?}", poll_id);

    let group_id = config::get().telegram.group_id;
    let bot_poll_msg = match tg()
        .send_poll(
            group_id,
            &tg_poll.question,
            option_texts.clone(),
            json!({
                "message_thread_id": topic_id,
                "is_anonymous": false,
                "allows_multiple_answers": tg_poll.allows_multiple_answers,
            }),
        )
        .await
    {
        Ok(m) => m,
        Err(err) => {
            crate::log_error!("[TG→Zalo] sendPoll failed: {err}");
            let _ = tg()
                .send_message(
                    group_id,
                    "❌ Không thể tạo bình chọn trên Zalo.",
                    json!({ "message_thread_id": topic_id }),
                )
                .await;
            return;
        }
    };

    let tg_poll_uuid = bot_poll_msg
        .poll
        .as_ref()
        .map(|p| p.id.clone())
        .unwrap_or_default();
    crate::log_info!(
        "[TG→Zalo] Bot TG poll sent: msgId={} uuid={}",
        bot_poll_msg.message_id,
        tg_poll_uuid
    );

    let zalo_options: Vec<PollOptionEntry> =
        if let Some(arr) = created.get("options").and_then(|v| v.as_array()) {
            arr.iter()
                .enumerate()
                .map(|(i, o)| {
                    let option_id = o
                        .get("option_id")
                        .or_else(|| o.get("optionId"))
                        .and_then(|v| v.as_i64())
                        .unwrap_or(i as i64);
                    let content = o
                        .get("content")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    PollOptionEntry { option_id, content }
                })
                .collect()
        } else {
            option_texts
                .iter()
                .enumerate()
                .map(|(i, text)| PollOptionEntry {
                    option_id: i as i64,
                    content: text.clone(),
                })
                .collect()
        };

    let score_items: Vec<(String, i64)> = zalo_options
        .iter()
        .map(|o| (o.content.clone(), 0))
        .collect();
    let score_text = format_poll_score_text(&score_items, 0, false, true);
    let lock_poll_id = poll_id.unwrap_or(0);

    if let Ok(tg_score_msg) = tg()
        .send_message(
            group_id,
            &score_text,
            json!({
                "message_thread_id": topic_id,
                "parse_mode": "HTML",
                "reply_parameters": {
                    "message_id": bot_poll_msg.message_id,
                    "allow_sending_without_reply": true
                },
                "reply_markup": {
                    "inline_keyboard": [[{
                        "text": "🔒 Khoá bình chọn",
                        "callback_data": format!("lock_poll:{lock_poll_id}")
                    }]]
                }
            }),
        )
        .await
    {
        if let Some(pid) = poll_id.filter(|&id| id != 0) {
            poll_store().save(PollEntry {
                poll_id: pid,
                zalo_group_id: zalo_id.to_string(),
                tg_poll_msg_id: bot_poll_msg.message_id,
                tg_orig_poll_msg_id: Some(msg.message_id),
                tg_poll_uuid,
                tg_score_msg_id: tg_score_msg.message_id,
                tg_thread_id: topic_id,
                options: zalo_options,
            });
        }
    }
}

pub async fn do_lock_poll(entry: &PollEntry, api: &ZaloApi) -> anyhow::Result<()> {
    api.lock_poll(entry.poll_id).await?;
    crate::log_info!("[TG→Zalo] Locked Zalo poll {}", entry.poll_id);

    let group_id = config::get().telegram.group_id;
    let _ = tg().stop_poll(group_id, entry.tg_poll_msg_id).await;
    if let Some(orig_id) = entry.tg_orig_poll_msg_id {
        let _ = tg().stop_poll(group_id, orig_id).await;
    }

    if let Ok(detail) = api.get_poll_detail(entry.poll_id).await {
        if let Some((opts, total, _)) = parse_poll_detail_options(&detail) {
            let score_text = format_poll_score_text(&opts, total, true, false);
            let _ = tg()
                .edit_message_text(
                    group_id,
                    entry.tg_score_msg_id,
                    &score_text,
                    json!({
                        "parse_mode": "HTML",
                        "reply_markup": { "inline_keyboard": [] }
                    }),
                )
                .await;
        }
    }
    Ok(())
}

async fn refresh_poll_score(entry: &PollEntry, api: &ZaloApi) {
    let detail = match with_zalo_retry("get_poll_detail", || async {
        api.get_poll_detail(entry.poll_id).await
    })
    .await
    {
        Ok(d) => d,
        Err(err) => {
            crate::log_warn!("[TG→Zalo] poll score refresh failed: {err}");
            return;
        }
    };

    let Some((opts, total, closed)) = parse_poll_detail_options(&detail) else {
        return;
    };
    let score_text = format_poll_score_text(&opts, total, closed, false);
    let reply_markup = if closed {
        json!({ "inline_keyboard": [] })
    } else {
        json!({
            "inline_keyboard": [[{
                "text": "🔒 Khoá bình chọn",
                "callback_data": format!("lock_poll:{}", entry.poll_id)
            }]]
        })
    };

    let group_id = config::get().telegram.group_id;
    if tg()
        .edit_message_text(
            group_id,
            entry.tg_score_msg_id,
            &score_text,
            json!({ "parse_mode": "HTML", "reply_markup": reply_markup }),
        )
        .await
        .is_err()
    {
        if let Ok(new_msg) = tg()
            .send_message(
                group_id,
                &score_text,
                json!({
                    "message_thread_id": entry.tg_thread_id,
                    "parse_mode": "HTML",
                    "reply_parameters": {
                        "message_id": entry.tg_poll_msg_id,
                        "allow_sending_without_reply": true
                    },
                    "reply_markup": reply_markup
                }),
            )
            .await
        {
            poll_store().update_score_msg(entry.poll_id, new_msg.message_id);
        }
    }
}

pub async fn dispatch_poll(ctx: &Ctx) {
    let Some(poll) = ctx.update.poll.as_ref() else {
        return;
    };
    if !poll.is_closed {
        return;
    }
    let Some(entry) = poll_store().get_by_tg_poll_uuid(&poll.id) else {
        return;
    };
    let Some(api) = current_zalo_api() else {
        return;
    };
    if let Err(err) = do_lock_poll(&entry, &api).await {
        crate::log_error!("[TG→Zalo] lockPoll error: {err}");
    }
}

pub async fn dispatch_poll_answer(ctx: &Ctx) {
    let Some(answer) = ctx.update.poll_answer.as_ref() else {
        return;
    };
    let tg_poll_uuid = &answer.poll_id;
    crate::log_info!(
        "[TG→Zalo] poll_answer: poll_id={} option_ids={:?}",
        tg_poll_uuid,
        answer.option_ids
    );
    let Some(entry) = poll_store().get_by_tg_poll_uuid(tg_poll_uuid) else {
        crate::log_info!("[TG→Zalo] poll_answer: unknown poll UUID {tg_poll_uuid}");
        return;
    };
    let Some(api) = current_zalo_api() else {
        return;
    };

    let option_ids: Vec<i64> = answer
        .option_ids
        .iter()
        .filter_map(|&idx| usize::try_from(idx).ok())
        .filter_map(|idx| entry.options.get(idx).map(|o| o.option_id))
        .collect();

    if option_ids.is_empty() {
        if let Err(err) = with_zalo_retry("vote_poll_unvote", || async {
            api.vote_poll(entry.poll_id, Vec::new()).await
        })
        .await
        {
            crate::log_warn!("[TG→Zalo] unvote failed: {err}");
        } else {
            crate::log_info!("[TG→Zalo] Unvoted poll {}", entry.poll_id);
        }
        refresh_poll_score(&entry, &api).await;
        return;
    }

    if let Err(err) = with_zalo_retry("vote_poll", || {
        let ids = option_ids.clone();
        let a = api.clone();
        async move { a.vote_poll(entry.poll_id, ids).await }
    })
    .await
    {
        crate::log_error!("[TG→Zalo] poll_answer error: {err}");
        return;
    }
    crate::log_info!(
        "[TG→Zalo] Voted poll {} options {:?}",
        entry.poll_id,
        option_ids
    );
    refresh_poll_score(&entry, &api).await;
}
