use crate::util::utf16;
use std::collections::HashMap;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone)]
pub struct ZaloStyle {
    pub start: usize,
    pub len: usize,
    pub st: String,
}

#[derive(Debug, Clone)]
pub struct ZaloMentionSpan {
    pub pos: usize,
    pub len: usize,
    pub r#type: u8,
    pub label: Option<String>,
}

/// Truncate a string to `max` visible grapheme clusters, appending `…` if cut.
pub fn truncate(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let gs: Vec<&str> = text.graphemes(true).collect();
    if gs.len() > max {
        let mut out: String = gs[..max - 1].concat();
        out.push('…');
        out
    } else {
        text.to_string()
    }
}

/// Escape characters special to Telegram HTML parse mode.
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Apply Zalo mention metadata to a plain-text message body using UTF-16 offsets.
pub fn apply_mentions_html(text: &str, mentions: &[ZaloMentionSpan]) -> String {
    if mentions.is_empty() {
        return escape_html(text);
    }
    let total_len16 = utf16::len16(text);
    let mut sorted: Vec<&ZaloMentionSpan> = mentions.iter().collect();
    sorted.sort_by_key(|m| m.pos);

    let mut result = String::new();
    let mut cursor = 0usize;

    for m in sorted {
        if m.len == 0 || m.pos < cursor || m.pos >= total_len16 {
            continue;
        }
        if m.pos > cursor {
            result.push_str(&escape_html(&utf16::slice16(text, cursor, m.pos)));
        }
        let end = (m.pos + m.len).min(total_len16);
        let span = utf16::slice16(text, m.pos, end);
        result.push_str("<b>");
        result.push_str(&escape_html(&span));
        result.push_str("</b>");
        cursor = end;
    }

    if cursor < total_len16 {
        result.push_str(&escape_html(&utf16::slice16_from(text, cursor)));
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TelegramTag {
    B = 0,
    I = 1,
    U = 2,
    S = 3,
}

impl TelegramTag {
    const ALL: [TelegramTag; 4] = [
        TelegramTag::B,
        TelegramTag::I,
        TelegramTag::U,
        TelegramTag::S,
    ];

    fn from_zalo(st: &str) -> Option<Self> {
        match st {
            "b" => Some(Self::B),
            "i" => Some(Self::I),
            "u" => Some(Self::U),
            "s" => Some(Self::S),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::B => "b",
            Self::I => "i",
            Self::U => "u",
            Self::S => "s",
        }
    }
}

/// Apply both Zalo text styles and mention spans using UTF-16 offsets, producing strictly nested
/// Telegram HTML.
pub fn apply_zalo_markup_html(
    text: &str,
    mentions: Option<&[ZaloMentionSpan]>,
    styles: Option<&[ZaloStyle]>,
) -> String {
    let total_len16 = utf16::len16(text);
    let mut starts: HashMap<usize, Vec<TelegramTag>> = HashMap::new();
    let mut ends: HashMap<usize, Vec<TelegramTag>> = HashMap::new();

    if let Some(styles) = styles {
        for style in styles {
            let Some(tag) = TelegramTag::from_zalo(&style.st) else {
                continue;
            };
            if style.len == 0 || style.start >= total_len16 {
                continue;
            }
            let end = (style.start + style.len).min(total_len16);
            starts.entry(style.start).or_default().push(tag);
            ends.entry(end).or_default().push(tag);
        }
    }

    let mut replacements: HashMap<usize, (usize, String)> = HashMap::new();
    if let Some(mentions) = mentions {
        let mut sorted: Vec<&ZaloMentionSpan> = mentions.iter().collect();
        sorted.sort_by(|a, b| a.pos.cmp(&b.pos).then_with(|| b.len.cmp(&a.len)));
        let mut occupied: Vec<(usize, usize)> = Vec::new();
        for mention in sorted {
            if mention.len == 0 || mention.pos >= total_len16 {
                continue;
            }
            let end = (mention.pos + mention.len).min(total_len16);
            if occupied.iter().any(|&(s, e)| mention.pos < e && end > s) {
                continue;
            }
            occupied.push((mention.pos, end));
            starts.entry(mention.pos).or_default().push(TelegramTag::B);
            ends.entry(end).or_default().push(TelegramTag::B);
            if let Some(label) = &mention.label {
                if !label.is_empty() {
                    replacements.insert(mention.pos, (end, label.clone()));
                }
            }
        }
    }

    if starts.is_empty() && replacements.is_empty() {
        return escape_html(text);
    }

    let mut counts = [0usize; 4];
    let mut open_tags: Vec<TelegramTag> = Vec::new();
    let mut result = String::new();

    let apply_events = |pos: usize, counts: &mut [usize; 4]| {
        if let Some(list) = ends.get(&pos) {
            for &tag in list {
                let idx = tag as usize;
                counts[idx] = counts[idx].saturating_sub(1);
            }
        }
        if let Some(list) = starts.get(&pos) {
            for &tag in list {
                counts[tag as usize] += 1;
            }
        }
    };

    let transition =
        |counts: &[usize; 4], open_tags: &mut Vec<TelegramTag>, result: &mut String| {
            let mut desired = Vec::with_capacity(4);
            for tag in TelegramTag::ALL {
                if counts[tag as usize] > 0 {
                    desired.push(tag);
                }
            }
            let mut common = 0usize;
            while common < open_tags.len()
                && common < desired.len()
                && open_tags[common] == desired[common]
            {
                common += 1;
            }
            for i in (common..open_tags.len()).rev() {
                result.push_str("</");
                result.push_str(open_tags[i].name());
                result.push('>');
            }
            for &tag in &desired[common..] {
                result.push('<');
                result.push_str(tag.name());
                result.push('>');
            }
            *open_tags = desired;
        };

    let mut pos = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(&ch) = chars.peek() {
        apply_events(pos, &mut counts);
        transition(&counts, &mut open_tags, &mut result);

        if let Some((rep_end, label)) = replacements.get(&pos) {
            result.push_str(&escape_html(label));
            for skipped in (pos + 1)..*rep_end {
                apply_events(skipped, &mut counts);
            }
            while pos < *rep_end {
                if let Some(c) = chars.next() {
                    pos += c.len_utf16();
                } else {
                    break;
                }
            }
            continue;
        }

        let ch_len16 = ch.len_utf16();
        chars.next();
        match ch {
            '&' => result.push_str("&amp;"),
            '<' => result.push_str("&lt;"),
            '>' => result.push_str("&gt;"),
            _ => result.push(ch),
        }
        if ch_len16 == 2 {
            apply_events(pos + 1, &mut counts);
        }
        pos += ch_len16;
    }

    apply_events(total_len16, &mut counts);
    transition(&counts, &mut open_tags, &mut result);
    for &tag in open_tags.iter().rev() {
        result.push_str("</");
        result.push_str(tag.name());
        result.push('>');
    }
    result
}

pub fn format_group_msg(sender_name: &str, content: &str) -> String {
    format!(
        "<b>{}:</b>\n{}",
        escape_html(&truncate(sender_name, 64)),
        escape_html(&truncate(content, 4096))
    )
}

pub fn format_group_msg_html(sender_name: &str, body_html: &str) -> String {
    format!(
        "<b>{}:</b>\n{}",
        escape_html(&truncate(sender_name, 64)),
        body_html
    )
}

pub fn group_caption(sender_name: &str) -> String {
    format!("<b>{}</b>", escape_html(&truncate(sender_name, 64)))
}

pub fn topic_name(name: &str, kind: u8) -> String {
    let prefix = if kind == 1 { "👥" } else { "👤" };
    let full = format!("{prefix} {name}");
    full.graphemes(true).take(128).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_strictly_nested_html(html: &str) {
        let mut stack: Vec<&str> = Vec::new();
        let bytes = html.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'<' {
                if let Some(rel_end) = html[i..].find('>') {
                    let tag_inner = &html[i + 1..i + rel_end];
                    if let Some(closing) = tag_inner.strip_prefix('/') {
                        if matches!(closing, "b" | "i" | "u" | "s") {
                            assert_eq!(stack.pop(), Some(closing), "invalid nesting in {html}");
                        }
                    } else if matches!(tag_inner, "b" | "i" | "u" | "s") {
                        stack.push(tag_inner);
                    }
                    i += rel_end + 1;
                    continue;
                }
            }
            i += 1;
        }
        assert!(stack.is_empty(), "unclosed tags in {html}: {stack:?}");
    }

    fn strip_supported_tags(html: &str) -> String {
        html.replace("<b>", "")
            .replace("</b>", "")
            .replace("<i>", "")
            .replace("</i>", "")
            .replace("<u>", "")
            .replace("</u>", "")
            .replace("<s>", "")
            .replace("</s>", "")
    }

    #[test]
    fn truncate_behavior() {
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abc", 4), "abc");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abcdef", 4).chars().count(), 4);
        assert_eq!(truncate("A👨‍👩‍👧‍👦B", 2), "A…");
        assert_eq!(truncate("e\u{0301}x", 1), "…");
        assert_eq!(truncate("abc", 0), "");
    }

    #[test]
    fn escape_html_behavior() {
        assert_eq!(escape_html("<a&b>"), "&lt;a&amp;b&gt;");
    }

    #[test]
    fn apply_mentions_html_sorts_and_ignores_invalid() {
        assert_eq!(
            apply_mentions_html(
                "Hi <An> & Bo",
                &[
                    ZaloMentionSpan {
                        pos: 10,
                        len: 2,
                        r#type: 0,
                        label: None
                    },
                    ZaloMentionSpan {
                        pos: 3,
                        len: 4,
                        r#type: 0,
                        label: None
                    },
                ],
            ),
            "Hi <b>&lt;An&gt;</b> &amp; <b>Bo</b>"
        );
        assert_eq!(
            apply_mentions_html(
                "abcdef",
                &[
                    ZaloMentionSpan {
                        pos: 1,
                        len: 3,
                        r#type: 0,
                        label: None
                    },
                    ZaloMentionSpan {
                        pos: 2,
                        len: 2,
                        r#type: 0,
                        label: None
                    },
                    ZaloMentionSpan {
                        pos: 9,
                        len: 1,
                        r#type: 0,
                        label: None
                    },
                    ZaloMentionSpan {
                        pos: 5,
                        len: 0,
                        r#type: 0,
                        label: None
                    },
                ],
            ),
            "a<b>bcd</b>ef"
        );
    }

    #[test]
    fn apply_mentions_html_handles_utf16_emoji_offsets() {
        // '👋' takes 2 UTF-16 units, ' ' takes 1 -> "@An" starts at UTF-16 offset 3
        let html = apply_mentions_html(
            "👋 @An",
            &[ZaloMentionSpan {
                pos: 3,
                len: 3,
                r#type: 0,
                label: None,
            }],
        );
        assert_eq!(html, "👋 <b>@An</b>");
    }

    #[test]
    fn apply_zalo_markup_html_cases() {
        assert_eq!(
            apply_zalo_markup_html(
                "<x>",
                None,
                Some(&[ZaloStyle {
                    start: 0,
                    len: 3,
                    st: "c_ff0000".into()
                }])
            ),
            "&lt;x&gt;"
        );

        let nested = apply_zalo_markup_html(
            "abcdef",
            None,
            Some(&[
                ZaloStyle {
                    start: 0,
                    len: 6,
                    st: "b".into(),
                },
                ZaloStyle {
                    start: 2,
                    len: 2,
                    st: "i".into(),
                },
            ]),
        );
        assert_eq!(nested, "<b>ab<i>cd</i>ef</b>");
        assert_strictly_nested_html(&nested);

        let crossing = apply_zalo_markup_html(
            "abcdef",
            None,
            Some(&[
                ZaloStyle {
                    start: 0,
                    len: 4,
                    st: "b".into(),
                },
                ZaloStyle {
                    start: 2,
                    len: 4,
                    st: "i".into(),
                },
            ]),
        );
        assert_strictly_nested_html(&crossing);
        assert_eq!(strip_supported_tags(&crossing), "abcdef");
        assert_eq!(crossing, "<b>ab<i>cd</i></b><i>ef</i>");

        let replaced = apply_zalo_markup_html(
            "hello @old!",
            Some(&[ZaloMentionSpan {
                pos: 6,
                len: 4,
                r#type: 0,
                label: Some("<New & Name>".into()),
            }]),
            Some(&[ZaloStyle {
                start: 0,
                len: 11,
                st: "i".into(),
            }]),
        );
        assert_strictly_nested_html(&replaced);
        assert_eq!(
            strip_supported_tags(&replaced),
            "hello &lt;New &amp; Name&gt;!"
        );
        assert_eq!(
            replaced,
            "<i>hello </i><b><i>&lt;New &amp; Name&gt;</i></b><i>!</i>"
        );

        let overlap_mentions = apply_zalo_markup_html(
            "abcdef",
            Some(&[
                ZaloMentionSpan {
                    pos: 1,
                    len: 4,
                    r#type: 0,
                    label: Some("ONE".into()),
                },
                ZaloMentionSpan {
                    pos: 2,
                    len: 2,
                    r#type: 0,
                    label: Some("TWO".into()),
                },
            ]),
            None,
        );
        assert_eq!(overlap_mentions, "a<b>ONE</b>f");
        assert_strictly_nested_html(&overlap_mentions);
    }

    #[test]
    fn apply_zalo_markup_html_utf16_emoji_and_vietnamese() {
        let html = apply_zalo_markup_html(
            "👋 Chào @old!",
            Some(&[ZaloMentionSpan {
                pos: 8,
                len: 4,
                r#type: 0,
                label: Some("Đặng".into()),
            }]),
            Some(&[ZaloStyle {
                start: 3,
                len: 10,
                st: "b".into(),
            }]),
        );
        assert_strictly_nested_html(&html);
        assert_eq!(html, "👋 <b>Chào Đặng!</b>");
    }

    #[test]
    fn group_and_topic_formatting() {
        assert_eq!(format_group_msg("<A>", "x&y"), "<b>&lt;A&gt;:</b>\nx&amp;y");
        assert_eq!(
            format_group_msg_html("<A>", "<i>x</i>"),
            "<b>&lt;A&gt;:</b>\n<i>x</i>"
        );
        assert_eq!(group_caption("<A>"), "<b>&lt;A&gt;</b>");
        assert_eq!(topic_name("Alice", 0), "👤 Alice");
        assert_eq!(topic_name("Team", 1), "👥 Team");

        let long_name = format!("{}👨‍👩‍👧‍👦tail", "a".repeat(124));
        let formatted = topic_name(&long_name, 1);
        assert_eq!(formatted.graphemes(true).count(), 128);
        assert!(!formatted.contains('\u{FFFD}'));
    }
}
