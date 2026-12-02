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

/// Compact per-character syllable representations for a filename containing Han characters.
/// Non-Han ASCII alphanumeric chars are kept as a single 1-char syllable so mixed names like
/// "2026年报" match "2026nb" or "2026nianbao".
#[derive(Debug, Clone)]
pub struct PinyinName {
    /// Each slot corresponds to one character of the name (skipping separators if needed via transitions).
    /// Up to 3 distinct readings per Han character.
    slots: Vec<Vec<String>>,
    /// Fast initial-letter string (first reading of each slot) for rapid pre-check.
    initials: String,
}

impl PinyinName {
    pub fn build(name: &str) -> Option<Self> {
        if !has_han(name) {
            return None;
        }
        let mut slots = Vec::with_capacity(name.chars().count());
        let mut initials = String::new();
        for ch in name.chars() {
            if let Some(multi) = ch.to_pinyin_multi() {
                let mut opts: Vec<String> = Vec::with_capacity(3);
                for py in multi {
                    let s = py.plain().to_ascii_lowercase();
                    if !s.is_empty() && !opts.contains(&s) {
                        opts.push(s);
                        if opts.len() >= 3 {
                            break;
                        }
                    }
                }
                if !opts.is_empty() {
                    if let Some(first) = opts[0].chars().next() {
                        initials.push(first);
                    }
                    slots.push(opts);
                    continue;
                }
            }
            if ch.is_ascii_alphanumeric() {
                let lower = ch.to_ascii_lowercase();
                initials.push(lower);
                slots.push(vec![lower.to_string()]);
            } else {
                // Keep separator boundary as empty marker (allows skipping punctuation between words)
                slots.push(Vec::new());
            }
        }
        Some(Self { slots, initials })
    }

    /// Match a lowercase ASCII pinyin query against any starting position in this name.
    /// Supports initials ("bg" -> "报告"), full pinyin ("baogao"), and mixed prefix ("bgao", "baog").
    pub fn matches(&self, query_lower: &str) -> bool {
        if query_lower.is_empty() {
            return true;
        }
        if self.initials.contains(query_lower) {
            return true;
        }
        let q = query_lower.as_bytes();
        let n = self.slots.len();
        for start in 0..n {
            if self.slots[start].is_empty() {
                continue;
            }
            if self.match_from(start, q, 0) {
                return true;
            }
        }
        false
    }

    fn match_from(&self, slot_idx: usize, q: &[u8], q_pos: usize) -> bool {
        if q_pos >= q.len() {
            return true;
        }
        if slot_idx >= self.slots.len() {
            return false;
        }
        let opts = &self.slots[slot_idx];
        if opts.is_empty() {
            // Skip punctuation/spaces transparently once matching has started.
            return self.match_from(slot_idx + 1, q, q_pos);
        }
        let rem = &q[q_pos..];
        for syl in opts {
            let sb = syl.as_bytes();
            if sb.is_empty() || sb[0] != rem[0] {
                continue;
            }
            // Case 1: entire remaining query is a prefix of this syllable (e.g. "baog" at "g" -> "gao").
            if sb.starts_with(rem) {
                return true;
            }
            // Case 2: full syllable matches a prefix of remaining query -> advance by full syllable.
            if rem.starts_with(sb) && self.match_from(slot_idx + 1, q, q_pos + sb.len()) {
                return true;
            }
            // Case 3: initial letter match -> advance by 1 char.
            if sb.len() > 1 && self.match_from(slot_idx + 1, q, q_pos + 1) {
                return true;
            }
            // Case 4: partial prefix of syllable (len >= 2) followed by next syllable? Usually not needed,
            // standard Chinese input uses either initial or full syllable; Case 1 already handles final partial syllable.
        }
        false
    }
}
