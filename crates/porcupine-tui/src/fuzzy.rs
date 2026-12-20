//! Fuzzy scoring for the modal pickers.
//!
//! Ported from the TypeScript cockpit reference (`packages/tui/src/fuzzy.ts`):
//! every query character must appear in order (not necessarily consecutive),
//! a lower score is a better match. Consecutive runs, word-boundary hits and
//! an exact hit are rewarded; gaps and late characters are penalized. A
//! trailing `letters+digits` / `digits+letters` query is retried swapped, so
//! `4o` still finds `gpt-4o`.
//!
//! All behaviour is exercised by the unit tests at the bottom of this module.

/// Result of one fuzzy match attempt.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FuzzyMatch {
    /// `true` when every query character was matched in order.
    pub matches: bool,
    /// Lower is better. Meaningful only when `matches` is `true`.
    pub score: f64,
}

impl FuzzyMatch {
    const NO: FuzzyMatch = FuzzyMatch {
        matches: false,
        score: 0.0,
    };
}

/// `true` for the characters that mark a word boundary in the reference
/// implementation (`/[\s\-_./:]/`).
fn is_boundary(c: char) -> bool {
    c.is_whitespace() || matches!(c, '-' | '_' | '.' | '/' | ':')
}

/// Score `query` against `text` (case-insensitive, subsequence).
pub fn fuzzy_match(query: &str, text: &str) -> FuzzyMatch {
    let query_lower: Vec<char> = query.to_lowercase().chars().collect();
    let text_lower: Vec<char> = text.to_lowercase().chars().collect();

    let primary = match_query(&query_lower, &text_lower);
    if primary.matches {
        return primary;
    }
    // Retry a `letters+digits` (or `digits+letters`) query swapped, so `4o`
    // still matches `gpt-4o` and vice versa.
    match swapped(&query_lower) {
        Some(alt) => {
            let alt_match = match_query(&alt, &text_lower);
            if alt_match.matches {
                FuzzyMatch {
                    matches: true,
                    score: alt_match.score + 5.0,
                }
            } else {
                primary
            }
        }
        None => primary,
    }
}

/// `gpt4o` <-> `4ogpt` style swap, mirroring the reference regexes.
fn swapped(query: &[char]) -> Option<Vec<char>> {
    let split = |q: &[char], letters_first: bool| -> Option<Vec<char>> {
        let mut i = 0usize;
        let first_pred: fn(char) -> bool = if letters_first {
            |c| c.is_ascii_lowercase()
        } else {
            |c| c.is_ascii_digit()
        };
        let second_pred: fn(char) -> bool = if letters_first {
            |c| c.is_ascii_digit()
        } else {
            |c| c.is_ascii_lowercase()
        };
        while i < q.len() && first_pred(q[i]) {
            i += 1;
        }
        if i == 0 || i == q.len() {
            return None;
        }
        if !q[i..].iter().all(|c| second_pred(*c)) {
            return None;
        }
        let mut out = Vec::with_capacity(q.len());
        out.extend_from_slice(&q[i..]);
        out.extend_from_slice(&q[..i]);
        Some(out)
    };
    split(query, true).or_else(|| split(query, false))
}

fn match_query(query: &[char], text: &[char]) -> FuzzyMatch {
    if query.is_empty() {
        return FuzzyMatch {
            matches: true,
            score: 0.0,
        };
    }
    if query.len() > text.len() {
        return FuzzyMatch::NO;
    }
    let mut query_index = 0usize;
    let mut score = 0.0f64;
    let mut last_match: Option<usize> = None;
    let mut consecutive = 0i32;

    for (i, tc) in text.iter().enumerate() {
        if query_index >= query.len() {
            break;
        }
        if *tc != query[query_index] {
            continue;
        }
        let boundary = i == 0 || is_boundary(text[i - 1]);
        match last_match {
            Some(last) if last + 1 == i => {
                consecutive += 1;
                score -= consecutive as f64 * 5.0;
            }
            Some(last) => {
                consecutive = 0;
                score += (i - last - 1) as f64 * 2.0;
            }
            None => consecutive = 0,
        }
        if boundary {
            score -= 10.0;
        }
        // Slight penalty for later matches.
        score += i as f64 * 0.1;
        last_match = Some(i);
        query_index += 1;
    }

    if query_index < query.len() {
        return FuzzyMatch::NO;
    }
    if query == text {
        score -= 100.0;
    }
    FuzzyMatch {
        matches: true,
        score,
    }
}

/// Filter and sort `items` by fuzzy match quality (best first). Whitespace-
/// and slash-separated tokens all have to match.
pub fn fuzzy_filter<T>(items: &[T], query: &str, get_text: impl Fn(&T) -> String) -> Vec<usize> {
    let tokens: Vec<&str> = query
        .trim()
        .split(|c: char| c.is_whitespace() || c == '/')
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return (0..items.len()).collect();
    }
    let mut scored: Vec<(usize, f64)> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let text = get_text(item);
        let mut total = 0.0f64;
        let mut all = true;
        for token in &tokens {
            let m = fuzzy_match(token, &text);
            if m.matches {
                total += m.score;
            } else {
                all = false;
                break;
            }
        }
        if all {
            scored.push((idx, total));
        }
    }
    scored.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    scored.into_iter().map(|(i, _)| i).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_match_is_the_best_score() {
        let exact = fuzzy_match("sonnet", "sonnet");
        let loose = fuzzy_match("sonnet", "claude-sonnet-4");
        assert!(exact.matches && loose.matches);
        assert!(
            exact.score < loose.score,
            "{} vs {}",
            exact.score,
            loose.score
        );
    }

    #[test]
    fn word_boundary_matches_beat_mid_word_matches() {
        let boundary = fuzzy_match("o", "a-o");
        let mid = fuzzy_match("o", "zzzo");
        assert!(
            boundary.score < mid.score,
            "{} vs {}",
            boundary.score,
            mid.score
        );
        // `gpt-4o` still matches on the boundary hit even though it is far right.
        let tail = fuzzy_match("o", "gpt-4o");
        assert!(tail.matches && tail.score < 10.0, "{}", tail.score);
        assert!(boundary.matches && mid.matches);
        assert!(
            boundary.score < mid.score,
            "{} vs {}",
            boundary.score,
            mid.score
        );
    }

    #[test]
    fn consecutive_runs_beat_scattered_characters() {
        let run = fuzzy_match("abc", "xabcx");
        let scattered = fuzzy_match("abc", "axbxc");
        assert!(run.matches && scattered.matches);
        assert!(
            run.score < scattered.score,
            "{} vs {}",
            run.score,
            scattered.score
        );
    }

    #[test]
    fn non_subsequences_do_not_match() {
        assert!(!fuzzy_match("zzz", "claude-sonnet-4").matches);
        assert!(!fuzzy_match("dcb", "abcdef").matches);
        // the query may not be longer than the text
        assert!(!fuzzy_match("abcdefgh", "abc").matches);
    }

    #[test]
    fn swapped_letter_digit_query_matches() {
        let m = fuzzy_match("4o", "gpt-4o");
        assert!(m.matches);
        let m2 = fuzzy_match("o4", "gpt-4o");
        assert!(m2.matches);
    }

    #[test]
    fn empty_query_matches_everything() {
        let m = fuzzy_match("", "anything");
        assert!(m.matches);
        assert_eq!(m.score, 0.0);
    }

    #[test]
    fn filter_orders_best_first_and_supports_tokens() {
        let items = ["gpt-4o", "claude-sonnet-4", "claude-opus-4", "sonnet-3.5"];
        let out = fuzzy_filter(&items, "sonnet", |s| s.to_string());
        // `sonnet-3.5` and `claude-sonnet-4` both contain a boundary hit on
        // `sonnet`; the exact prefix `sonnet-3.5` ranks first.
        assert_eq!(out.first().copied(), Some(3));
        assert!(out.len() >= 2 && out.contains(&1));
        // non-matching items are dropped
        assert!(!out.contains(&0));

        let multi = fuzzy_filter(&items, "claude opus", |s| s.to_string());
        assert_eq!(multi, vec![2]);
    }

    #[test]
    fn empty_filter_keeps_original_order() {
        let items = ["a", "b", "c"];
        assert_eq!(
            fuzzy_filter(&items, "   ", |s| s.to_string()),
            vec![0, 1, 2]
        );
    }
}
