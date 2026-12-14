use napi_derive::napi;

#[napi(object)]
#[derive(Debug, Clone, PartialEq)]
pub struct FuzzyMatchResult {
    pub matches: bool,
    pub score: f64,
}

/// Extract the byte length of an ANSI/OSC/APC escape sequence starting at `pos` in `bytes`.
/// Exact parity with `extractAnsiCode` in `packages/tui/src/utils.ts`.
#[inline]
pub fn ansi_escape_len(bytes: &[u8], pos: usize) -> usize {
    if pos >= bytes.len() || bytes[pos] != 0x1b {
        return 0;
    }
    if pos + 1 >= bytes.len() {
        return 0;
    }
    match bytes[pos + 1] {
        // CSI sequence: ESC [ ... [mGKHJ]
        b'[' => {
            let mut j = pos + 2;
            while j < bytes.len() {
                match bytes[j] {
                    b'm' | b'G' | b'K' | b'H' | b'J' => return j + 1 - pos,
                    _ => j += 1,
                }
            }
            0
        }
        // OSC sequence: ESC ] ... BEL (0x07) or ST (ESC \)
        b']' => {
            let mut j = pos + 2;
            while j < bytes.len() {
                if bytes[j] == 0x07 {
                    return j + 1 - pos;
                }
                if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                    return j + 2 - pos;
                }
                j += 1;
            }
            0
        }
        // APC sequence: ESC _ ... BEL (0x07) or ST (ESC \)
        b'_' => {
            let mut j = pos + 2;
            while j < bytes.len() {
                if bytes[j] == 0x07 {
                    return j + 1 - pos;
                }
                if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                    return j + 2 - pos;
                }
                j += 1;
            }
            0
        }
        _ => 0,
    }
}

/// Strip ANSI, OSC, and APC control sequences in a single linear pass.
#[napi]
pub fn strip_terminal_sequences(input: String) -> String {
    let bytes = input.as_bytes();
    if memchr::memchr(0x1b, bytes).is_none() {
        return input;
    }

    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let len = ansi_escape_len(bytes, i);
            if len > 0 {
                i += len;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    // Safe because we only remove complete ASCII escape sequences.
    unsafe { String::from_utf8_unchecked(out) }
}

#[napi(object)]
#[derive(Debug, Clone, PartialEq)]
pub struct TruncatedFragment {
    pub text: String,
    pub width: i32,
}

/// Fast-path ANSI-aware truncation for strings whose visible characters are printable ASCII or tabs.
/// Returns `None` if any non-ASCII/control byte is encountered so callers fall back to Unicode grapheme truncation.
#[napi]
pub fn truncate_fragment_fast(input: String, max_width: i32) -> Option<TruncatedFragment> {
    if max_width <= 0 || input.is_empty() {
        return Some(TruncatedFragment {
            text: String::new(),
            width: 0,
        });
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len().min((max_width as usize).saturating_mul(4)));
    let mut pending_ansi: Vec<u8> = Vec::new();
    let mut width: i32 = 0;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            let len = ansi_escape_len(bytes, i);
            if len > 0 {
                pending_ansi.extend_from_slice(&bytes[i..i + len]);
                i += len;
                continue;
            }
            return None;
        }
        let char_w = if b == b'\t' {
            3
        } else if (0x20..=0x7e).contains(&b) {
            1
        } else {
            return None;
        };
        if width + char_w > max_width {
            break;
        }
        if !pending_ansi.is_empty() {
            out.extend_from_slice(&pending_ansi);
            pending_ansi.clear();
        }
        out.push(b);
        width += char_w;
        i += 1;
    }

    // Safe because only ASCII bytes and valid ASCII ANSI sequences were copied.
    let text = unsafe { String::from_utf8_unchecked(out) };
    Some(TruncatedFragment { text, width })
}

/// Fast-path terminal visible width for strings whose visible characters are printable ASCII or tabs
/// (with optional ANSI/OSC/APC escape sequences). Returns `-1` if any non-ASCII or control char
/// is encountered so the caller can fall back to full Unicode grapheme width calculation.
#[napi]
pub fn visible_width_fast(input: String) -> i32 {
    let bytes = input.as_bytes();
    let mut width: i32 = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            let len = ansi_escape_len(bytes, i);
            if len > 0 {
                i += len;
                continue;
            }
            return -1;
        }
        if b == b'\t' {
            width += 3;
            i += 1;
        } else if (0x20..=0x7e).contains(&b) {
            width += 1;
            i += 1;
        } else {
            return -1;
        }
    }
    width
}

#[inline]
fn is_word_boundary_char(c: char) -> bool {
    c.is_whitespace() || matches!(c, '-' | '_' | '.' | '/' | ':')
}

fn match_query_chars(query_chars: &[char], text_chars: &[char]) -> FuzzyMatchResult {
    if query_chars.is_empty() {
        return FuzzyMatchResult {
            matches: true,
            score: 0.0,
        };
    }
    if query_chars.len() > text_chars.len() {
        return FuzzyMatchResult {
            matches: false,
            score: 0.0,
        };
    }

    let mut query_index = 0usize;
    let mut score = 0.0f64;
    let mut last_match_index: isize = -1;
    let mut consecutive_matches = 0i32;

    for (i, &tc) in text_chars.iter().enumerate() {
        if query_index >= query_chars.len() {
            break;
        }
        if tc == query_chars[query_index] {
            let is_boundary = i == 0 || is_word_boundary_char(text_chars[i - 1]);
            if last_match_index == (i as isize) - 1 {
                consecutive_matches += 1;
                score -= f64::from(consecutive_matches) * 5.0;
            } else {
                consecutive_matches = 0;
                if last_match_index >= 0 {
                    score += ((i as isize - last_match_index - 1) as f64) * 2.0;
                }
            }
            if is_boundary {
                score -= 10.0;
            }
            score += (i as f64) * 0.1;
            last_match_index = i as isize;
            query_index += 1;
        }
    }

    if query_index < query_chars.len() {
        return FuzzyMatchResult {
            matches: false,
            score: 0.0,
        };
    }

    if query_chars == text_chars {
        score -= 100.0;
    }

    FuzzyMatchResult {
        matches: true,
        score,
    }
}

fn swap_alphanumeric(query_lower: &str) -> Option<String> {
    let bytes = query_lower.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut split = 0;
    if bytes[0].is_ascii_lowercase() {
        while split < bytes.len() && bytes[split].is_ascii_lowercase() {
            split += 1;
        }
        if split == bytes.len() {
            return None;
        }
        if bytes[split..].iter().all(|b| b.is_ascii_digit()) {
            let mut swapped = String::with_capacity(bytes.len());
            swapped.push_str(&query_lower[split..]);
            swapped.push_str(&query_lower[..split]);
            return Some(swapped);
        }
    } else if bytes[0].is_ascii_digit() {
        while split < bytes.len() && bytes[split].is_ascii_digit() {
            split += 1;
        }
        if split == bytes.len() {
            return None;
        }
        if bytes[split..].iter().all(|b| b.is_ascii_lowercase()) {
            let mut swapped = String::with_capacity(bytes.len());
            swapped.push_str(&query_lower[split..]);
            swapped.push_str(&query_lower[..split]);
            return Some(swapped);
        }
    }
    None
}

fn fuzzy_match_core(query_lower: &str, text_chars: &[char]) -> FuzzyMatchResult {
    let query_chars: Vec<char> = query_lower.chars().collect();
    let primary = match_query_chars(&query_chars, text_chars);
    if primary.matches {
        return primary;
    }
    if let Some(swapped) = swap_alphanumeric(query_lower) {
        let swapped_chars: Vec<char> = swapped.chars().collect();
        let swapped_match = match_query_chars(&swapped_chars, text_chars);
        if swapped_match.matches {
            return FuzzyMatchResult {
                matches: true,
                score: swapped_match.score + 5.0,
            };
        }
    }
    primary
}

/// Fuzzy match with exact scoring parity to `packages/tui/src/fuzzy.ts`.
#[napi]
pub fn fuzzy_match(query: String, text: String) -> FuzzyMatchResult {
    let query_lower = query.to_lowercase();
    let text_chars: Vec<char> = text.to_lowercase().chars().collect();
    fuzzy_match_core(&query_lower, &text_chars)
}

/// Filter and rank an entire list of candidate strings in one native call.
/// Returns the matching indices sorted by ascending total score.
#[napi]
pub fn fuzzy_filter_indices(texts: Vec<String>, query: String) -> Vec<u32> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (0..texts.len() as u32).collect();
    }

    let tokens: Vec<String> = trimmed
        .split(|c: char| c.is_whitespace() || c == '/')
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect();

    if tokens.is_empty() {
        return (0..texts.len() as u32).collect();
    }

    let mut scored: Vec<(u32, f64)> = Vec::with_capacity(texts.len().min(64));
    for (idx, text) in texts.iter().enumerate() {
        let text_chars: Vec<char> = text.to_lowercase().chars().collect();
        let mut total = 0.0f64;
        let mut all_match = true;
        for token in &tokens {
            let m = fuzzy_match_core(token, &text_chars);
            if m.matches {
                total += m.score;
            } else {
                all_match = false;
                break;
            }
        }
        if all_match {
            scored.push((idx as u32, total));
        }
    }

    scored.sort_by(|a, b| a.1.total_cmp(&b.1));
    scored.into_iter().map(|(i, _)| i).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_csi_osc_apc() {
        let s = "\x1b[31mhello\x1b[0m \x1b]8;;https://example.com\x07link\x1b]8;;\x07\x1b_pi:c\x07!".to_string();
        assert_eq!(strip_terminal_sequences(s), "hello link!");
    }

    #[test]
    fn visible_width_fast_handles_ascii_ansi_and_bails_on_unicode() {
        assert_eq!(visible_width_fast("\x1b[1;32mabc\tdef\x1b[0m".to_string()), 9);
        assert_eq!(visible_width_fast("hello 🚀".to_string()), -1);
    }

    #[test]
    fn fuzzy_match_alphanumeric_swap_and_order() {
        let m = fuzzy_match("gpt4".to_string(), "4gpt-mini".to_string());
        assert!(m.matches);
        let indices = fuzzy_filter_indices(
            vec!["src/foo/bar.ts".into(), "README.md".into(), "src/bar/foo.ts".into()],
            "src bar".into(),
        );
        assert_eq!(indices.len(), 2);
    }
}
