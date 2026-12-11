/// Return the number of UTF-16 code units in `s` (matches JavaScript `String.prototype.length`).
pub fn len16(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Slice `s` by UTF-16 code unit offsets `[start..end)` (matches JavaScript `String.prototype.slice`).
pub fn slice16(s: &str, start: usize, end: usize) -> String {
    if start >= end {
        return String::new();
    }
    let units: Vec<u16> = s.encode_utf16().skip(start).take(end - start).collect();
    String::from_utf16_lossy(&units)
}

/// Slice `s` from UTF-16 code unit offset `start` to the end.
pub fn slice16_from(s: &str, start: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().skip(start).collect();
    String::from_utf16_lossy(&units)
}

/// Convert a UTF-16 code unit offset in `s` to the nearest UTF-8 byte offset (snapping down on
/// surrogate boundaries and clamping to `s.len()`).
pub fn utf16_to_byte_offset(s: &str, utf16_offset: usize) -> usize {
    let mut u16_pos = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        if u16_pos >= utf16_offset {
            return byte_idx;
        }
        let next_u16 = u16_pos + ch.len_utf16();
        if next_u16 > utf16_offset {
            return byte_idx;
        }
        u16_pos = next_u16;
    }
    s.len()
}

/// Convert a UTF-8 byte offset in `s` to a UTF-16 code unit offset.
pub fn byte_to_utf16_offset(s: &str, byte_offset: usize) -> usize {
    let mut clamped = byte_offset.min(s.len());
    while clamped > 0 && !s.is_char_boundary(clamped) {
        clamped -= 1;
    }
    s[..clamped].encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_len_and_slicing_handles_emoji_and_vietnamese() {
        let s = "A👋Tiếng Việt";
        // 'A' (1) + '👋' (2) + "Tiếng Việt" (10) = 13 UTF-16 units
        assert_eq!(len16(s), 13);
        assert_eq!(slice16(s, 0, 1), "A");
        assert_eq!(slice16(s, 1, 3), "👋");
        assert_eq!(slice16(s, 3, 8), "Tiếng");
        assert_eq!(slice16_from(s, 3), "Tiếng Việt");
        assert_eq!(slice16(s, 5, 3), "");
        assert_eq!(slice16_from(s, 99), "");
    }

    #[test]
    fn utf16_and_byte_offset_round_trip() {
        let s = "Xin 👋 chào Đặng";
        for (byte_idx, _) in s.char_indices() {
            let u16_idx = byte_to_utf16_offset(s, byte_idx);
            assert_eq!(utf16_to_byte_offset(s, u16_idx), byte_idx);
        }
        assert_eq!(utf16_to_byte_offset(s, len16(s)), s.len());
        assert_eq!(byte_to_utf16_offset(s, s.len()), len16(s));
        // Mid-surrogate snaps down to start of '👋' (byte 4)
        assert_eq!(utf16_to_byte_offset(s, 5), 4);
    }
}
