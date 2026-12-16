use pinyin::ToPinyinMulti;

#[inline]
pub fn is_han(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
            | 0x2CEB0..=0x2EBEF
            | 0x30000..=0x3134F
    )
}

#[inline]
pub fn has_han(s: &str) -> bool {
    s.chars().any(is_han)
}

/// True if a query term is eligible for Chinese pinyin matching:
/// at least 2 ASCII chars and contains at least one ASCII letter.
#[inline]
pub fn is_pinyin_term(term: &str) -> bool {
    if term.len() < 2 || !term.is_ascii() {
        return false;
    }
    let mut has_alpha = false;
    for b in term.bytes() {
        if b.is_ascii_alphabetic() {
            has_alpha = true;
        } else if !b.is_ascii_digit() {
            return false;
        }
    }
    has_alpha
}

#[derive(Clone, Copy)]
enum Slot {
    /// Up to 3 distinct static lowercase pinyin readings for a Han character.
    Han([&'static str; 3], u8),
    /// Single lowercase ASCII alphanumeric byte.
    Ascii(u8),
    /// Punctuation/space boundary that can be skipped once a match has started.
    Sep,
}

/// Zero-persistent-RAM on-demand Chinese pinyin matcher against a filename containing Han chars.
/// Supports initials ("bg" -> "报告"), full pinyin ("baogao"), and mixed prefixes ("bgao", "2026nb").
/// Uses static `&'static str` readings from the `pinyin` crate with zero per-char `String` allocations.
pub fn matches_pinyin(name: &str, query_lower: &str) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    let q = query_lower.as_bytes();
    let mut slots: Vec<Slot> = Vec::with_capacity(32);

    for ch in name.chars() {
        if let Some(multi) = ch.to_pinyin_multi() {
            let mut arr = [""; 3];
            let mut len = 0u8;
            for py in multi {
                let s = py.plain();
                if !s.is_empty() && !arr[..len as usize].contains(&s) {
                    arr[len as usize] = s;
                    len += 1;
                    if len >= 3 {
                        break;
                    }
                }
            }
            if len > 0 {
                slots.push(Slot::Han(arr, len));
                continue;
            }
        }
        if ch.is_ascii_alphanumeric() {
            slots.push(Slot::Ascii(ch.to_ascii_lowercase() as u8));
        } else {
            slots.push(Slot::Sep);
        }
    }

    let n = slots.len();
    for start in 0..n {
        if matches!(slots[start], Slot::Sep) {
            continue;
        }
        if match_from(&slots, start, q, 0) {
            return true;
        }
    }
    false
}

fn match_from(slots: &[Slot], slot_idx: usize, q: &[u8], q_pos: usize) -> bool {
    if q_pos >= q.len() {
        return true;
    }
    if slot_idx >= slots.len() {
        return false;
    }
    let rem = &q[q_pos..];
    match slots[slot_idx] {
        Slot::Sep => match_from(slots, slot_idx + 1, q, q_pos),
        Slot::Ascii(b) => {
            if b != rem[0] {
                return false;
            }
            match_from(slots, slot_idx + 1, q, q_pos + 1)
        }
        Slot::Han(arr, len) => {
            for &syl in &arr[..len as usize] {
                let sb = syl.as_bytes();
                if sb.is_empty() || sb[0] != rem[0] {
                    continue;
                }
                // Case 1: remaining query is a prefix of this syllable (e.g. "baog" at "g" -> "gao").
                if sb.starts_with(rem) {
                    return true;
                }
                // Case 2: full syllable matches prefix of remaining query.
                if rem.starts_with(sb) && match_from(slots, slot_idx + 1, q, q_pos + sb.len()) {
                    return true;
                }
                // Case 3: initial letter match -> advance by 1 byte.
                if sb.len() > 1 && match_from(slots, slot_idx + 1, q, q_pos + 1) {
                    return true;
                }
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinyin_matches_initials_full_and_mixed() {
        assert!(matches_pinyin("2026年度报告.pdf", "bg"));
        assert!(matches_pinyin("2026年度报告.pdf", "baogao"));
        assert!(matches_pinyin("2026年度报告.pdf", "ndbg"));
        assert!(matches_pinyin("2026年度报告.pdf", "2026ndbg"));
        assert!(matches_pinyin("2026年度报告.pdf", "bgao"));
        assert!(matches_pinyin("2026年度报告.pdf", "baog"));
        assert!(!matches_pinyin("2026年度报告.pdf", "xyz"));
    }
}
