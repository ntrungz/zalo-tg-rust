use crate::store::{alias_cache, msg_store, sent_msg_store, user_cache};
use crate::telegram::types::MessageEntity;
use crate::zalo::zca::models::{MessageStyle, SendMessageMention, SendMessageQuote, ThreadType};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

pub const MAX_ZALO_TEXT_LENGTH: usize = 2000;

/// Length of `s` in UTF-16 code units.
pub fn len16(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Convert a UTF-16 code-unit offset to a UTF-8 byte index in `s` (clamped to `s.len()`).
fn u16_to_byte_idx(s: &str, target_u16: usize) -> usize {
    let mut u16_pos = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        if u16_pos >= target_u16 {
            return byte_idx;
        }
        u16_pos += ch.len_utf16();
    }
    s.len()
}

/// Slice `s` using UTF-16 code-unit offsets `[start, end)`, clamped safely to char boundaries.
pub fn slice16(s: &str, start: usize, end: usize) -> &str {
    if start >= end {
        return "";
    }
    let b_start = u16_to_byte_idx(s, start);
    let b_end = u16_to_byte_idx(s, end);
    if b_start >= b_end {
        ""
    } else {
        &s[b_start..b_end]
    }
}

/// Split long text into chunks of at most `MAX_ZALO_TEXT_LENGTH` (2000) UTF-16 code units,
/// preferring paragraph (`\n\n`), line (`\n`), or space (` `) boundaries without ever
/// splitting a multi-byte char or UTF-16 surrogate pair.
pub fn split_long_text(text: &str) -> Vec<String> {
    if len16(text) <= MAX_ZALO_TEXT_LENGTH {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut start_byte = 0usize;

    while start_byte < text.len() {
        let rest = &text[start_byte..];
        let mut u16_count = 0usize;
        let mut max_end_byte = rest.len();

        for (byte_idx, ch) in rest.char_indices() {
            let next_u16 = u16_count + ch.len_utf16();
            if next_u16 > MAX_ZALO_TEXT_LENGTH {
                max_end_byte = byte_idx;
                break;
            }
            u16_count = next_u16;
        }

        // Guard against pathological edge case (MAX_ZALO_TEXT_LENGTH >= 2 guarantees progress).
        if max_end_byte == 0 {
            if let Some((_, ch)) = rest.char_indices().next() {
                max_end_byte = ch.len_utf8();
            } else {
                break;
            }
        }

        if start_byte + max_end_byte >= text.len() {
            chunks.push(rest.to_string());
            break;
        }

        let window = &rest[..max_end_byte];
        let rel_end = if let Some(pos) = window.rfind("\n\n").filter(|&p| p > 0) {
            pos
        } else if let Some(pos) = window.rfind('\n').filter(|&p| p > 0) {
            pos
        } else if let Some(pos) = window.rfind(' ').filter(|&p| p > 0) {
            pos
        } else {
            max_end_byte
        };

        chunks.push(rest[..rel_end].to_string());
        start_byte += rel_end;
    }

    chunks
}

/// Convert Telegram `entities` / `caption_entities` (`bold`, `italic`, `underline`,
/// `strikethrough`) into Zalo `MessageStyle` spans (in UTF-16 offsets).
pub fn entities_to_zalo_styles(
    entities: &[MessageEntity],
    offset_delta: usize,
) -> Vec<MessageStyle> {
    let mut styles = Vec::new();
    for e in entities {
        if e.length == 0 {
            continue;
        }
        let st = match e.r#type.as_str() {
            "bold" => "b",
            "italic" => "i",
            "underline" => "u",
            "strikethrough" => "s",
            _ => continue,
        };
        styles.push(MessageStyle {
            start: e.offset + offset_delta,
            len: e.length,
            st: st.to_string(),
        });
    }
    styles
}

/// Clip and shift `MessageStyle` spans to a chunk starting at `chunk_start_u16`
/// with length `chunk_len_u16`.
pub fn slice_styles_for_chunk(
    styles: &[MessageStyle],
    chunk_start_u16: usize,
    chunk_len_u16: usize,
) -> Vec<MessageStyle> {
    let chunk_end_u16 = chunk_start_u16 + chunk_len_u16;
    let mut out = Vec::new();
    for s in styles {
        let s_end = s.start + s.len;
        let overlap_start = s.start.max(chunk_start_u16);
        let overlap_end = s_end.min(chunk_end_u16);
        if overlap_end > overlap_start {
            out.push(MessageStyle {
                start: overlap_start - chunk_start_u16,
                len: overlap_end - overlap_start,
                st: s.st.clone(),
            });
        }
    }
    out
}

static AT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"@([\p{L}\p{N}_]+(?:\s[\p{L}\p{N}_]+){0,3})").expect("valid @mention regex")
});

static ALL_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(all|everyone|tất\s*cả)$").expect("valid @all regex"));

/// Resolve TG mention entities (or plain-text `@Name` patterns) in `text` to Zalo
/// `SendMessageMention` objects using UTF-16 offsets.
pub fn resolve_tg_mentions(
    text: &str,
    entities: &[MessageEntity],
    for_zalo_group: bool,
    zalo_id: Option<&str>,
) -> Vec<SendMessageMention> {
    resolve_tg_mentions_with(
        text,
        entities,
        for_zalo_group,
        zalo_id,
        |name, gid| user_cache().resolve_by_name_in_group(name, gid),
        |name| alias_cache().resolve_by_alias(name),
        |name| user_cache().resolve_by_name(name),
    )
}

pub fn resolve_tg_mentions_with<FGroup, FAlias, FGlobal>(
    text: &str,
    entities: &[MessageEntity],
    for_zalo_group: bool,
    zalo_id: Option<&str>,
    resolve_in_group: FGroup,
    resolve_alias: FAlias,
    resolve_global: FGlobal,
) -> Vec<SendMessageMention>
where
    FGroup: Fn(&str, &str) -> Option<String>,
    FAlias: Fn(&str) -> Option<String>,
    FGlobal: Fn(&str) -> Option<String>,
{
    let mut result = Vec::new();
    if !for_zalo_group {
        return result;
    }

    let lookup = |raw_name: &str| -> Option<String> {
        zalo_id
            .and_then(|gid| resolve_in_group(raw_name, gid))
            .or_else(|| resolve_alias(raw_name))
            .or_else(|| resolve_global(raw_name))
    };

    // 1. Named TG entities (@username or text_mention with user object)
    for e in entities {
        if e.r#type == "mention" && e.length > 1 {
            let raw_name = slice16(text, e.offset + 1, e.offset + e.length);
            if let Some(uid) = lookup(raw_name) {
                result.push(SendMessageMention {
                    pos: e.offset,
                    uid,
                    len: e.length,
                });
            }
        } else if e.r#type == "text_mention" {
            if let Some(user) = &e.user {
                let raw_name = match &user.last_name {
                    Some(last) if !last.is_empty() => format!("{} {last}", user.first_name),
                    _ => user.first_name.clone(),
                };
                if let Some(uid) = lookup(&raw_name) {
                    result.push(SendMessageMention {
                        pos: e.offset,
                        uid,
                        len: e.length,
                    });
                }
            }
        }
    }

    // 2. Plain-text @Name patterns (only if no entity matched above)
    if result.is_empty() {
        for caps in AT_PATTERN.captures_iter(text) {
            let Some(full) = caps.get(0) else { continue };
            let Some(captured_m) = caps.get(1) else {
                continue;
            };
            let captured = captured_m.as_str();
            let pos_u16 = len16(&text[..full.start()]);

            if ALL_PATTERN.is_match(captured) {
                result.push(SendMessageMention {
                    pos: pos_u16,
                    uid: "-1".to_string(),
                    len: len16(full.as_str()),
                });
                continue;
            }

            let words: Vec<&str> = captured.split(' ').collect();
            for end in (1..=words.len()).rev() {
                let candidate = words[..end].join(" ");
                if let Some(uid) = lookup(&candidate) {
                    result.push(SendMessageMention {
                        pos: pos_u16,
                        uid,
                        len: 1 + len16(&candidate), // '@' + candidate
                    });
                    break;
                }
            }
        }
    }

    result
}

/// When a TG user replies to a forwarded Zalo message from ANOTHER person in a group,
/// prepend `"@Name "` so the Zalo recipient sees who is being addressed.
pub fn build_reply_auto_mention(
    reply_to_msg_id: Option<i64>,
    thread_type: ThreadType,
) -> Option<(String, SendMessageMention)> {
    let reply_id = reply_to_msg_id?;
    if thread_type != ThreadType::Group {
        return None;
    }
    if sent_msg_store().get(reply_id).is_some() {
        return None;
    }
    let quote = msg_store().get_quote(reply_id)?;
    let name = user_cache().get_name(&quote.uid_from)?;
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mention_text = format!("@{trimmed}");
    let mention_len = len16(&mention_text);
    Some((
        format!("{mention_text} "),
        SendMessageMention {
            pos: 0,
            uid: quote.uid_from,
            len: mention_len,
        },
    ))
}

pub fn normalize_phone_search_query(query: &str) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '(' | ')' | '.' | ' ' | '-'))
    {
        return None;
    }
    let digits_only: String = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits_only.len() < 9 || digits_only.len() > 15 {
        return None;
    }
    Some(digits_only)
}

pub fn get_zalo_quote(tg_msg_id: Option<i64>) -> Option<SendMessageQuote> {
    let tg_id = tg_msg_id?;
    let from_msg_store = msg_store().get_quote(tg_id)?;
    if from_msg_store.cli_msg_id.is_empty() || from_msg_store.cli_msg_id == "0" {
        crate::log_info!(
            "[TG→Zalo] getZaloQuote: found in msgStore but cliMsgId not yet confirmed ({}) — skipping quote for tgMsgId={tg_id}",
            from_msg_store.cli_msg_id
        );
        return None;
    }
    Some(SendMessageQuote {
        content: from_msg_store.content,
        msg_type: from_msg_store.msg_type,
        property_ext: Value::Null,
        uid_from: from_msg_store.uid_from,
        msg_id: from_msg_store.msg_id,
        cli_msg_id: from_msg_store.cli_msg_id,
        ts: from_msg_store.ts,
        ttl: from_msg_store.ttl,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::types::User;

    #[test]
    fn split_long_text_handles_short_and_utf16_surrogates() {
        assert_eq!(split_long_text("hello"), vec!["hello"]);

        // 1500 emojis = 3000 UTF-16 code units -> must split cleanly without breaking surrogate pairs
        let emojis: String = "😀".repeat(1500);
        let chunks = split_long_text(&emojis);
        assert_eq!(chunks.len(), 2);
        assert_eq!(len16(&chunks[0]), 2000);
        assert_eq!(len16(&chunks[1]), 1000);
        assert_eq!(chunks.concat(), emojis);
    }

    #[test]
    fn split_long_text_prefers_paragraph_line_and_space_boundaries() {
        let part1 = "a".repeat(1500);
        let part2 = "b".repeat(800);
        let text = format!("{part1}\n\n{part2}");
        let chunks = split_long_text(&text);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], part1);
        assert_eq!(chunks[1], format!("\n\n{part2}"));
    }

    #[test]
    fn resolve_tg_mentions_utf16_offsets_with_emoji_and_fallback_order() {
        // "Hi 😀 @Alice" -> "Hi " (3) + "😀" (2) + " " (1) = UTF-16 offset 6 for "@Alice" (len 6)
        let text = "Hi 😀 @Alice";
        let entities = vec![MessageEntity {
            r#type: "mention".into(),
            offset: 6,
            length: 6,
            url: None,
            user: None,
        }];

        let resolved = resolve_tg_mentions_with(
            text,
            &entities,
            true,
            Some("grp1"),
            |name, gid| {
                if gid == "grp1" && name == "Alice" {
                    Some("uid_group".into())
                } else {
                    None
                }
            },
            |_| Some("uid_alias".into()),
            |_| Some("uid_global".into()),
        );
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].pos, 6);
        assert_eq!(resolved[0].len, 6);
        assert_eq!(resolved[0].uid, "uid_group");

        // Plain-text fallback with emoji prefix and @all
        let plain = "🎉 @Bob và @all";
        let plain_res = resolve_tg_mentions_with(
            plain,
            &[],
            true,
            Some("grp1"),
            |_, _| None,
            |name| {
                if name == "Bob" {
                    Some("uid_bob".into())
                } else {
                    None
                }
            },
            |_| None,
        );
        assert_eq!(plain_res.len(), 2);
        // "🎉 " = 2 + 1 = 3
        assert_eq!(plain_res[0].pos, 3);
        assert_eq!(plain_res[0].len, 4); // "@Bob"
        assert_eq!(plain_res[0].uid, "uid_bob");
        // "🎉 @Bob và " = 3 + 4 + 4 = 11
        assert_eq!(plain_res[1].pos, 11);
        assert_eq!(plain_res[1].len, 4); // "@all"
        assert_eq!(plain_res[1].uid, "-1");
    }

    #[test]
    fn resolve_tg_mentions_text_mention_and_dm_guard() {
        let text = "Hello Minh Nguyen";
        let entities = vec![MessageEntity {
            r#type: "text_mention".into(),
            offset: 6,
            length: 11,
            url: None,
            user: Some(User {
                id: 1,
                is_bot: false,
                first_name: "Minh".into(),
                last_name: Some("Nguyen".into()),
                username: None,
            }),
        }];

        // DM should return empty
        let dm = resolve_tg_mentions_with(
            text,
            &entities,
            false,
            None,
            |_, _| None,
            |_| None,
            |_| Some("uid_minh".into()),
        );
        assert!(dm.is_empty());

        // Group falls back to global cache if not in group/alias
        let grp = resolve_tg_mentions_with(
            text,
            &entities,
            true,
            Some("grp1"),
            |_, _| None,
            |_| None,
            |name| {
                if name == "Minh Nguyen" {
                    Some("uid_minh".into())
                } else {
                    None
                }
            },
        );
        assert_eq!(grp.len(), 1);
        assert_eq!(grp[0].uid, "uid_minh");
        assert_eq!(grp[0].pos, 6);
        assert_eq!(grp[0].len, 11);
    }

    #[test]
    fn entities_to_zalo_styles_maps_and_slices_across_chunks() {
        let entities = vec![
            MessageEntity {
                r#type: "bold".into(),
                offset: 0,
                length: 5,
                url: None,
                user: None,
            },
            MessageEntity {
                r#type: "italic".into(),
                offset: 10,
                length: 10,
                url: None,
                user: None,
            },
            MessageEntity {
                r#type: "underline".into(),
                offset: 25,
                length: 4,
                url: None,
                user: None,
            },
            MessageEntity {
                r#type: "strikethrough".into(),
                offset: 30,
                length: 3,
                url: None,
                user: None,
            },
            MessageEntity {
                r#type: "code".into(),
                offset: 35,
                length: 2,
                url: None,
                user: None,
            },
        ];
        let styles = entities_to_zalo_styles(&entities, 2);
        assert_eq!(styles.len(), 4);
        assert_eq!(styles[0].st, "b");
        assert_eq!(styles[0].start, 2);
        assert_eq!(styles[1].st, "i");
        assert_eq!(styles[2].st, "u");
        assert_eq!(styles[3].st, "s");

        let chunk_styles = slice_styles_for_chunk(&styles, 15, 20);
        assert_eq!(chunk_styles.len(), 3);
        assert_eq!(chunk_styles[0].start, 0);
        assert_eq!(chunk_styles[0].len, 7); // italic [12, 22) clipped to [15, 35) -> [15, 22)
    }

    #[test]
    fn normalize_phone_search_query_cases() {
        assert_eq!(
            normalize_phone_search_query("094.495.3545"),
            Some("0944953545".into())
        );
        assert_eq!(
            normalize_phone_search_query(" +84 912-345-678 "),
            Some("84912345678".into())
        );
        assert_eq!(normalize_phone_search_query("12345"), None);
        assert_eq!(normalize_phone_search_query("Nguyen Van A"), None);
        assert_eq!(normalize_phone_search_query("   "), None);
    }
}
