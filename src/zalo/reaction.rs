use serde_json::Value;
use std::collections::HashSet;

fn normalize_message_id(value: Option<&Value>) -> Option<String> {
    let v = value?;
    let raw = match v {
        Value::Null => return None,
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0" {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn push_unique(out: &mut Vec<String>, seen: &mut HashSet<String>, id: Option<String>) {
    if let Some(id) = id {
        if seen.insert(id.clone()) {
            out.push(id);
        }
    }
}

/// Return the IDs of the message(s) targeted by a zca-js reaction event.
///
/// Zalo mobile commonly emits `gMsgID = 0` for direct-message reactions while
/// `cMsgID` still contains the usable target ID. The outer `msgId`/`cliMsgId`
/// identify the reaction event itself on current zca-js payloads, so they are
/// used only as a compatibility fallback when `content.rMsg` is absent/empty.
pub fn extract_reaction_target_msg_ids(data: &Value) -> Vec<String> {
    if data.is_null() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(r_msg) = data
        .get("content")
        .and_then(|c| c.get("rMsg"))
        .and_then(|r| r.as_array())
    {
        for target in r_msg {
            push_unique(
                &mut out,
                &mut seen,
                normalize_message_id(target.get("gMsgID")),
            );
            push_unique(
                &mut out,
                &mut seen,
                normalize_message_id(target.get("cMsgID")),
            );
        }
    }

    if !out.is_empty() {
        return out;
    }

    push_unique(&mut out, &mut seen, normalize_message_id(data.get("msgId")));
    push_unique(
        &mut out,
        &mut seen,
        normalize_message_id(data.get("cliMsgId")),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn uses_cmsg_id_when_zalo_mobile_emits_gmsg_id_0() {
        let data = json!({
            "msgId": "reaction-event-id",
            "cliMsgId": "reaction-client-id",
            "content": { "rMsg": [{ "gMsgID": 0, "cMsgID": 1782286269667_i64 }] }
        });
        assert_eq!(
            extract_reaction_target_msg_ids(&data),
            vec!["1782286269667"]
        );
    }

    #[test]
    fn prefers_target_ids_over_outer_reaction_event_ids() {
        let data = json!({
            "msgId": "event-global",
            "cliMsgId": "event-client",
            "content": { "rMsg": [{ "gMsgID": "target-global", "cMsgID": "target-client" }] }
        });
        assert_eq!(
            extract_reaction_target_msg_ids(&data),
            vec!["target-global", "target-client"]
        );
    }

    #[test]
    fn collects_every_target_in_catch_up_reaction_payload() {
        let data = json!({
            "content": {
                "rMsg": [
                    { "gMsgID": "g1", "cMsgID": "c1" },
                    { "gMsgID": "g2", "cMsgID": "c2" }
                ]
            }
        });
        assert_eq!(
            extract_reaction_target_msg_ids(&data),
            vec!["g1", "c1", "g2", "c2"]
        );
    }

    #[test]
    fn deduplicates_ids_while_preserving_first_seen_order() {
        let data = json!({
            "content": {
                "rMsg": [
                    { "gMsgID": "same", "cMsgID": "same" },
                    { "gMsgID": "same", "cMsgID": "other" }
                ]
            }
        });
        assert_eq!(
            extract_reaction_target_msg_ids(&data),
            vec!["same", "other"]
        );
    }

    #[test]
    fn filters_zero_blank_null_like_and_whitespace_only_ids() {
        let data = json!({
            "content": {
                "rMsg": [
                    { "gMsgID": " 0 ", "cMsgID": "  " },
                    { "gMsgID": 0, "cMsgID": null }
                ]
            }
        });
        assert_eq!(extract_reaction_target_msg_ids(&data), Vec::<String>::new());
    }

    #[test]
    fn falls_back_to_outer_ids_for_legacy_payloads_without_rmsg_targets() {
        let data = json!({ "msgId": " m1 ", "cliMsgId": "c1" });
        assert_eq!(extract_reaction_target_msg_ids(&data), vec!["m1", "c1"]);
    }

    #[test]
    fn handles_missing_payload_safely() {
        assert_eq!(
            extract_reaction_target_msg_ids(&Value::Null),
            Vec::<String>::new()
        );
        assert_eq!(
            extract_reaction_target_msg_ids(&json!({})),
            Vec::<String>::new()
        );
    }
}
