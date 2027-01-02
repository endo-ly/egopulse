use chrono::{DateTime, Utc};

use crate::storage::SearchTokens;

use super::query::{MAX_RIPPLE, MIN_RIPPLE};

const SNIPPET_MAX_CHARS: usize = 400;
const SNIPPET_LEAD_CHARS: usize = 80;

const EVENT_LEXICAL_WEIGHT: f64 = 0.70;
const EVENT_RIPPLE_WEIGHT: f64 = 0.20;
const EVENT_RECENCY_WEIGHT: f64 = 0.10;

const ROLLUP_LEXICAL_WEIGHT: f64 = 0.75;
const ROLLUP_RIPPLE_WEIGHT: f64 = 0.15;
const ROLLUP_RECENCY_WEIGHT: f64 = 0.10;

const MESSAGE_LEXICAL_WEIGHT: f64 = 0.85;
const MESSAGE_RECENCY_WEIGHT: f64 = 0.15;

const RECENCY_DECAY_DAYS: f64 = 90.0;
const SECONDS_PER_DAY: f64 = 86_400.0;
const LIKE_LEXICAL_SCORE: f64 = 0.5;

pub(super) fn lexical_score(bm25: Option<f64>, tokens: &SearchTokens) -> f64 {
    if let Some(bm25) = bm25 {
        let raw = (-bm25).max(0.0);
        return raw / (1.0 + raw);
    }
    if tokens.is_empty() {
        0.0
    } else {
        LIKE_LEXICAL_SCORE
    }
}

fn ripple_norm(strength: i64) -> f64 {
    (strength - MIN_RIPPLE) as f64 / (MAX_RIPPLE - MIN_RIPPLE) as f64
}

fn recency_norm(time: DateTime<Utc>, now: DateTime<Utc>) -> f64 {
    let age_seconds = (now - time).num_seconds().max(0);
    let age_days = age_seconds as f64 / SECONDS_PER_DAY;
    (-age_days / RECENCY_DECAY_DAYS).exp()
}

pub(super) fn event_score(
    lexical: f64,
    ripple_strength: i64,
    time: DateTime<Utc>,
    now: DateTime<Utc>,
) -> f64 {
    lexical * EVENT_LEXICAL_WEIGHT
        + ripple_norm(ripple_strength) * EVENT_RIPPLE_WEIGHT
        + recency_norm(time, now) * EVENT_RECENCY_WEIGHT
}

pub(super) fn rollup_score(
    lexical: f64,
    max_ripple: i64,
    time: DateTime<Utc>,
    now: DateTime<Utc>,
) -> f64 {
    lexical * ROLLUP_LEXICAL_WEIGHT
        + ripple_norm(max_ripple) * ROLLUP_RIPPLE_WEIGHT
        + recency_norm(time, now) * ROLLUP_RECENCY_WEIGHT
}

pub(super) fn message_score(lexical: f64, time: DateTime<Utc>, now: DateTime<Utc>) -> f64 {
    lexical * MESSAGE_LEXICAL_WEIGHT + recency_norm(time, now) * MESSAGE_RECENCY_WEIGHT
}

pub(super) fn extract_snippet(text: &str, tokens: &SearchTokens) -> String {
    let normalized = text.replace("\r\n", " ").replace(['\n', '\r'], " ");
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() <= SNIPPET_MAX_CHARS {
        return normalized;
    }

    let start = find_match_char_index(&normalized, tokens)
        .map(|index| index.saturating_sub(SNIPPET_LEAD_CHARS))
        .unwrap_or(0);
    let prefix_len = usize::from(start > 0);
    let max_content = SNIPPET_MAX_CHARS - prefix_len - 1;
    let end = (start + max_content).min(chars.len());
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < chars.len() { "…" } else { "" };
    format!(
        "{prefix}{}{suffix}",
        chars[start..end].iter().collect::<String>()
    )
}

fn find_match_char_index(text: &str, tokens: &SearchTokens) -> Option<usize> {
    let mut lowered: Vec<(usize, char)> = Vec::new();
    for (index, ch) in text.chars().enumerate() {
        for lower in ch.to_lowercase() {
            lowered.push((index, lower));
        }
    }

    let mut best: Option<usize> = None;
    for token in tokens.fts.iter().chain(tokens.like.iter()) {
        let lowered_token: Vec<char> = token.chars().flat_map(char::to_lowercase).collect();
        if lowered_token.is_empty() || lowered_token.len() > lowered.len() {
            continue;
        }
        let window_count = lowered.len() - lowered_token.len() + 1;
        for window_start in 0..window_count {
            let matches = lowered[window_start..window_start + lowered_token.len()]
                .iter()
                .map(|(_, ch)| *ch)
                .eq(lowered_token.iter().copied());
            if matches {
                let original_index = lowered[window_start].0;
                best = Some(match best {
                    Some(current) => current.min(original_index),
                    None => original_index,
                });
                break;
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(fts: &[&str], like: &[&str]) -> SearchTokens {
        SearchTokens {
            fts: fts.iter().map(|s| s.to_string()).collect(),
            like: like.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn snippet_centers_on_case_insensitive_match_and_respects_character_limit() {
        // Arrange
        let filler = "あ".repeat(300);
        let body = format!("{filler}\nNeedle Marker\n{}", "い".repeat(400));
        let query_tokens = tokens(&["needle"], &[]);

        // Act
        let snippet = extract_snippet(&body, &query_tokens);

        // Assert
        assert!(snippet.contains("Needle Marker"));
        assert!(snippet.starts_with('…'));
        assert!(snippet.ends_with('…'));
        assert!(snippet.chars().count() <= 400);
        assert!(!snippet.contains('\n'));
    }

    #[test]
    fn snippet_starts_from_head_without_query_and_keeps_multibyte_boundaries() {
        // Arrange
        let body = "漢字と絵文字😀".repeat(80);
        let query_tokens = tokens(&[], &[]);

        // Act
        let snippet = extract_snippet(&body, &query_tokens);

        // Assert
        assert!(snippet.starts_with("漢字と絵文字😀"));
        assert!(snippet.ends_with('…'));
        assert_eq!(snippet.chars().count(), 400);
    }

    #[test]
    fn score_weights_of_each_source_sum_to_one() {
        // Arrange
        let weights_by_source = [
            (
                "events",
                vec![
                    EVENT_LEXICAL_WEIGHT,
                    EVENT_RIPPLE_WEIGHT,
                    EVENT_RECENCY_WEIGHT,
                ],
            ),
            (
                "rollups",
                vec![
                    ROLLUP_LEXICAL_WEIGHT,
                    ROLLUP_RIPPLE_WEIGHT,
                    ROLLUP_RECENCY_WEIGHT,
                ],
            ),
            (
                "messages",
                vec![MESSAGE_LEXICAL_WEIGHT, MESSAGE_RECENCY_WEIGHT],
            ),
        ];

        for (source, weights) in weights_by_source {
            // Act
            let total: f64 = weights.iter().sum();

            // Assert
            assert!((total - 1.0).abs() <= 1e-12, "{source}: {total}");
        }
    }

    #[test]
    fn ripple_norm_maps_the_ripple_range_to_the_unit_interval() {
        // Arrange
        let (weakest, strongest) = (MIN_RIPPLE, MAX_RIPPLE);

        // Act
        let normalized = (ripple_norm(weakest), ripple_norm(strongest));

        // Assert
        assert_eq!(normalized, (0.0, 1.0));
    }

    #[test]
    fn recency_does_not_give_future_events_a_bonus_over_now() {
        // Arrange
        let now = DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .expect("now")
            .with_timezone(&Utc);
        let past = now - chrono::Duration::days(30);
        let future = now + chrono::Duration::days(30);

        // Act
        let past_score = recency_norm(past, now);
        let now_score = recency_norm(now, now);
        let future_score = recency_norm(future, now);

        // Assert
        assert!(past_score < now_score);
        assert_eq!(future_score, now_score);
    }
}
